# First External Agent Onboarding

Connect an external MCP client or scheduled watcher to a Harksome workspace safely, verify permissions before writing anything, rehearse one supervised simulated action, and know how to resume, troubleshoot, revoke, or onboard agency client workspaces.

**Compatibility note:** Existing Comet service URLs, `mcp_servers.comet`, the `comet` CLI binary, and `COMET_*` environment variables continue to work unchanged.

**Safety defaults:** Optional [provider requests](providers.md) use the operator’s own keys. External agents connect over Streamable HTTP at `/mcp` (`MCP-Protocol-Version: 2025-11-25`, 128 KiB request limit). Prospect outreach, autonomous grants, LinkedIn live delivery, and newsletter broadcasts remain off unless explicitly configured and restarted on the server. All examples below use fictional identifiers and `.invalid` addresses.

---

## 1. Signed-in First Run for the Owner

### Hosted HTTPS deployment (Railway with owner email sign-in)

OAuth consent and OAuth connection management require an authenticated browser session established via email sign-in (not human bearer token sign-in).

1. Confirm the hosted instance has `RAILWAY_PUBLIC_DOMAIN`, verified transactional Resend delivery (`COMET_RESEND_DELIVERY`, `COMET_RESEND_FROM`, `COMET_RESEND_API_KEY`), and bootstrap owner variables (`COMET_LOGIN_WORKSPACE`, `COMET_LOGIN_ACTOR`, `COMET_LOGIN_EMAIL`)—or `COMET_SIGNUP=enabled` for self-service trial workspaces. See [README](../README.md#email-sign-in-on-railway) and [Organizations and client workspaces](tenancy.md).
2. Open `https://harksome.example.invalid/` in your browser and request a sign-in link with your owner email. Harksome always returns a generic acknowledgement and rate-limits requests to one per minute (at most five per 15 minutes).
3. Open the link within 15 minutes and choose **Continue**. This creates a 12-hour HTTPS-only browser session (`__Host-comet_session`).
4. Create an external agent inside the workspace via **Workspaces → Team & Access → Agent credentials → Create agent token** (or `POST /api/tenants` with `action: "agent_create"`):
   - Agents created in the console start **enabled, read-only, and messaging-blocked** (`can_write: false`, `can_publish: false`, `send_mode: "deny"`, `autonomy_mode: "review"`).
   - Store the one-time agent bearer token outside version control if your client uses direct bearer authentication. Keep owner credentials completely separate from agent credentials (`/mcp` rejects human tokens with HTTP `403`; `/api/*` rejects agent tokens with HTTP `403`).
5. Open **Settings → Connected agents** to review the new agent's write permission, messaging state (`deny`, `review`, `allow`), and autonomy mode (`Review`, `Campaign`, `Autonomous`), and check **Settings → Accounts & Unipile** to confirm whether external delivery is off (`simulation`) before running your first test.

### Local loopback development run

On a disposable local PostgreSQL 18 database (`http://127.0.0.1:4317`):

- Run `comet init 'Demo'` (or `comet agent <WORKSPACE_UUID> <NAME>` for an extra agent) and `comet serve`.
- Sign in to the console at `http://127.0.0.1:4317/` with `human_token` only; give external MCP clients `agent_token` only.
- Note that local CLI `comet init` / `comet agent` creates agents with `can_write: true` and `send_mode: "review"` (still simulation-only by default), and OAuth routes are mounted only when `RAILWAY_PUBLIC_DOMAIN` is configured—use direct bearer tokens on loopback.

---

## 2. OAuth 2.1 Setup (Hosted HTTPS Deployments)

When `RAILWAY_PUBLIC_DOMAIN` and owner email sign-in are configured, MCP clients can connect with OAuth 2.1 Authorization Code + `S256` PKCE instead of copying a static bearer token.

### Discovery and registration

1. **Protected resource metadata (RFC 9728):**
   - `GET https://harksome.example.invalid/.well-known/oauth-protected-resource/mcp` (also served at `/.well-known/oauth-protected-resource`).
   - Advertises `resource: "https://harksome.example.invalid/mcp"`, `authorization_servers`, `scopes_supported: ["mcp:read", "mcp:write"]`, and `bearer_methods_supported: ["header"]`.
   - Unauthenticated or rejected requests to `/mcp` return HTTP `401` with a `WWW-Authenticate: Bearer resource_metadata="..."` challenge header.
2. **Authorization server metadata (RFC 8414):**
   - `GET https://harksome.example.invalid/.well-known/oauth-authorization-server`.
   - Advertises `/oauth/authorize`, `/oauth/token`, `/oauth/revoke`, `/oauth/register`, `response_types_supported: ["code"]`, `grant_types_supported: ["authorization_code", "refresh_token"]`, `token_endpoint_auth_methods_supported: ["none"]`, `code_challenge_methods_supported: ["S256"]`, and `client_id_metadata_document_supported: false` (Harksome never fetches external client metadata URLs).
3. **Dynamic client registration (RFC 7591):**
   - `POST /oauth/register` (`Content-Type: application/json`) for **public clients only** (`token_endpoint_auth_method: "none"`, no `client_secret`).
   - Supply 1–8 canonical `redirect_uris` (no userinfo, query string, fragment, or port `0`).
   - Loopback `http://` callbacks (`localhost`, `127.0.0.1`, `[::1]`) are allowed and match across dynamic loopback ports per RFC 8252 §7.3 (binding the exact requested `redirect_uri` to the authorization code).
   - Remote `https://` callbacks require a public DNS hostname distinct from Harksome's own host; if the server operator sets `COMET_OAUTH_ALLOWED_REDIRECT_HOSTS`, dynamic registrations must match that host allowlist.

### Authorization, consent, and token rotation

1. Direct the user's browser to `/oauth/authorize` with `response_type=code`, `client_id`, registered `redirect_uri`, `code_challenge` + `code_challenge_method=S256`, requested `scope` (`mcp:read` or `mcp:write`), `resource=https://harksome.example.invalid/mcp`, and `state`.
2. In the **same browser**, sign in to Harksome as an enabled workspace owner or admin, choose the target workspace if needed, select an **existing enabled native agent** in that workspace, review the requested scope, and approve.
   - Harksome does not auto-create agents during consent; create the agent first.
   - Linked agency target actors cannot be authorized via OAuth—see [Agency Onboarding](#8-agency-onboarding).
3. Exchange the authorization code at `POST /oauth/token` (`application/x-www-form-urlencoded`) with `grant_type=authorization_code`, `code`, `redirect_uri`, `client_id`, `code_verifier`, and `resource=https://harksome.example.invalid/mcp`.
4. Handle token lifetimes and rotation strictly:
   - Access tokens expire after **1 hour** (`expires_in: 3600`).
   - Refresh tokens (when `refresh_token` was registered) expire after **14 days**, within a **30-day maximum grant lifetime**, and **rotate on every refresh**.
   - Persist the new refresh token and discard the old one immediately. Replaying a rotated refresh token triggers OAuth 2.1 reuse detection and revokes the entire grant family.

---

## 3. Scopes, Permissions, and Read-Only Preflight

Harksome enforces layered authority on every `/mcp` call. A tool appearing in `tools/list` or `capabilities` never authorizes execution by itself.

| Layer | Where it is controlled | Effect |
| --- | --- | --- |
| OAuth scope | Consent screen (`mcp:read` vs `mcp:write`) | `mcp:read` blocks every non-read-only tool. `mcp:write` permits eligible writes but **only narrows**—it never elevates the underlying agent's permissions. |
| Workspace binding | Connection type | OAuth tokens stay strictly bound to one workspace (`workspace_bound: true`). Direct agent bearer tokens can target linked agency workspaces by passing `workspace_id` on each call. |
| Agent permissions | **Settings → Connected agents** | Controls `enabled`, `can_write`, `can_publish`, `send_mode` (`deny`, `review`, `allow`), and `autonomy_mode` (`review`, `campaign`, `autonomous`). |
| Delegated operations | **Settings → Agent permissions** | Expiring owner mandates for privileged `console_*`, `tenant_*`, `owner_*`, field-schema, and reachability-write tools. |
| Server switches & subscription | Environment config & billing | `outreach_status` gates external delivery; an inactive subscription blocks new writes and dispatch claims while preserving read and stop controls. |

### Run the read-only preflight (`scripts/customer_probe.py`)

`scripts/customer_probe.py` checks `tools/list`, `identity`, `workspace_list`, `capabilities`, `outreach_status`, and sender readiness (`sender_list`) without modifying data, querying customer contacts/messages, or printing credentials, workspace names, or sender addresses.

It makes **no network requests by default** until `--run` is explicitly passed, accepts only `https://` or local loopback `http://` URLs on `/mcp`, and reads the bearer credential strictly from an environment variable (default `COMET_AGENT`).

```sh
# 1. Export your agent bearer token or OAuth access token (never pass tokens as CLI flags)
export COMET_AGENT='<your-agent-or-oauth-bearer-token>'

# 2. Validate URL and token environment locally (dry run — zero network requests)
python3 -B scripts/customer_probe.py --url "https://harksome.example.invalid/mcp"

# 3. Execute the read-only preflight against your workspace
python3 -B scripts/customer_probe.py --run --url "https://harksome.example.invalid/mcp"
```

Useful options:

- `--token-env HARKSOME_OAUTH_TOKEN` — read the bearer token from a custom environment variable name.
- `--from-env` — resolve the endpoint from `COMET_HOST` (HTTPS bare hostname) or `COMET_PORT` (loopback HTTP) instead of `--url`.
- `--workspace-id 22222222-2222-4222-8222-222222222222` — probe a linked agency client workspace explicitly.
- `--expect-agent 44444444-4444-4444-8444-444444444444` — verify the resolved actor UUID matches expectations.
- `--json` — emit the sanitized, non-disclosing preflight report as JSON.

---

## 4. Supervised First Simulated Action

Run your first write and review cycle in simulation mode using strictly fictional `@example.invalid` data before ever configuring a live sender.

1. **Confirm preflight posture:** Run `scripts/customer_probe.py --run ...` and confirm:
   - `identity` shows `transport=simulation` and `external_delivery=no`.
   - `capabilities` shows `subscription=active` and `can_write=yes` (if using OAuth, confirm `scope=read-write`, i.e. `mcp:write`; if created via console, enable write access in **Settings → Connected agents**).
   - `send_mode=review` and `autonomy_mode=review` (in **Settings → Connected agents**, turn off messaging block and select **Review**).
2. **Create a fictional contact:** Have your agent call `contact_create` with a unique `request_id` (1–128 chars), fictional name, and reserved address such as `pat.example@example.invalid`. Record the returned `id` and `version`.
3. **Queue a supervised simulated message:** Have your agent call `message_send` with a new `request_id`, `contact_id`, current `version`, `subject`, and `body`.
   - `message_send` **always simulates** and never delivers external mail, even on live servers.
   - With `send_mode=review`, Harksome queues an immutable pending request with a 24-hour approval window instead of executing immediately.
4. **Approve or reject as the owner:** Open **Inbox** in the Harksome owner console, inspect the queued message, and approve or reject it.
5. **Confirm the recorded outcome:** Have your agent call `message_status` with the returned action `id` (or read `events_since`) to confirm the owner decision (`simulated` once approved, or rejected/cancelled).
6. **Optional campaign rehearsal:** When ready to test scheduled multi-touch outreach in simulation, call `audience_save` → `campaign_save` → `plan_preview` (executes the real validation inside a rolled-back transaction with `saved: false`, `local_time`, and warnings, reserving no capacity) → `plan_save` (with `request_id`), then approve the exact plan version in **Inbox**.

---

## 5. Resume After a Disconnect

External agents poll for changes. Event subscriptions never start model work. Choose either stateless cursor polling or a durable filtered subscription, and always keep mutation keys idempotent.

### Option A: Incremental cursor polling (`events_since`)

1. Call `events_since` with `after: <last_cursor>` (a non-negative integer; start at `0` or your stored checkpoint) and `limit` (1–100, default 25).
2. Process the returned page, then persist `cursor` durably before moving on.
3. On reconnect, resume from the saved `cursor`. Event IDs are monotonic per workspace; numeric gaps are expected (for example from rolled-back `plan_preview` calls or other workspaces) and do not indicate missed events.
4. For agent reminders, poll `wake_list`, claim due items with `wake_claim` (10-minute lease; use a fresh `request_id` per claim), and acknowledge with `wake_complete` before the lease expires.

### Option B: Durable filtered MCP subscriptions (`event_subscription_*`)

1. Create a pull-only subscription scoped to your agent with `event_subscription_create` (`request_id`, optional `name`, optional `after` cursor—omit to start at the current workspace head or pass `0` for history—and optional `filter` with `kinds`, `kind_prefixes`, `contact_id`, and `exclude_self: true`). Each agent may keep up to 25 active subscriptions; no webhook URLs exist.
2. Pull matching events with `event_subscription_pull` (`subscription_id`, optional `limit` 1–100, optional `wait_ms` `0`–`30000` for bounded long-polling). Pulling does **not** advance `ack_cursor`.
3. Persist or process the returned events first, deduplicating by `(workspace_id, event_id)` because unacknowledged events may be redelivered after a disconnect.
4. Call `event_subscription_ack` with `subscription_id` and the returned `next_cursor`.
5. After a restart, call `event_subscription_list` to recover active subscription IDs and cursors; call `event_subscription_unsubscribe` when retiring a consumer.

### Retrying interrupted writes safely

Every mutating MCP tool accepts a `request_id` (1–128 characters). After a network timeout or disconnect, retry with the **exact same `request_id` and identical arguments** to receive the stored result without duplicating side effects. Reusing a `request_id` with different arguments is refused, and a refused call stores nothing.

---

## 6. External Agent Watcher: Heartbeat & Service Troubleshooting

`scripts/watch.py` is an optional external runner that polls Harksome on a schedule or interval outside Harksome, wakes only the fixed sibling `scripts/codex.sh` when external events or due reminders arrive, and consumes zero model capacity while idle. See [External Agent Watcher](agent-watcher.md) for `systemd`, Kubernetes `CronJob`, and durable runner templates.

### Service heartbeat layout

- Use a dedicated `--state <dir>` per agent UUID (`0700` directory, `0600` files). Inside it, `watch.py` maintains:
  - `<agent_id>.cursor` — last committed event ID (advances only after idle/ignored polls or a zero exit from `scripts/codex.sh`).
  - `<agent_id>.state.json` — binds the cursor to `(workspace_id, agent_id, endpoint)` and tracks active reminder cooldowns.
  - `<agent_id>.lock` — non-blocking exclusive `flock` preventing overlapping runs for the same agent.
- Prefer scheduler-driven `--once --max-runs 1` (e.g., `systemd` timer or `CronJob` with `concurrencyPolicy: Forbid`) over an unsupervised long-running shell loop so crashed ticks restart cleanly from the unchanged cursor.
- Before debugging the watcher, verify server health with `GET /health` (`database_ready`, `worker_healthy`, `worker.consecutive_failures`, `worker.last_poll_at`) and verify MCP auth/permissions with `scripts/customer_probe.py --run ...`.

### Troubleshooting reference

| Symptom / Error | Likely Cause | Resolution |
| --- | --- | --- |
| `AgentLockError` immediately on start | Another watcher instance for the same agent UUID already holds `<agent_id>.lock` (overlapping timer or slow previous run). | Enforce one concurrent job per agent (`concurrencyPolicy: Forbid` or single `systemd` timer), check running processes, and ensure `--codex-timeout` (default `540`s) fits inside your schedule cadence. |
| `PolicyError`: state binding mismatch | `<agent_id>.state.json` is bound to a different `(workspace_id, agent_id, endpoint)` (for example after switching from loopback to HTTPS or rotating to a different agent). | Use a separate `--state` directory per agent and environment. Never reuse a cursor directory across workspaces or endpoints. |
| `AuthError` (HTTP `401` or `403`) | Missing/revoked token, disabled agent, expired OAuth access token, or human owner token supplied on `/mcp`. | Run `scripts/customer_probe.py --run ...`. Note that `scripts/watch.py` expects a non-expiring single-agent bearer token in `COMET_AGENT` and does not run OAuth token refresh. Confirm the agent is enabled in **Settings → Connected agents**. |
| `PolicyError`: `Refusing non-simulation service` | Workspace reports `external_delivery: true` (`transport: "restricted"`), but `--restricted-live` was not passed. | Keep simulation workspaces for testing. For an authorized restricted-live workspace, pass `--restricted-live --expect-workspace <UUID> --expect-agent <UUID>` (get exact UUIDs from `customer_probe.py`). |
| `PolicyError`: forbidden environment variables in `--restricted-live` | Server, owner, database, deployment, provider, or other-agent env vars (`COMET_HUMAN`, `DATABASE_URL`, `RAILWAY_*`, `UNIPILE_*`, `COMET_UNIPILE_*`, `COMET_RESEND_*`, `AWS_*`, etc.) are present in the watcher environment. | Run the watcher in an isolated environment file/secret containing only `COMET_HOST`, `COMET_AGENT`, and Codex CLI credentials. |
| Watcher polls cleanly but never invokes Codex | Either `--require-grant` preconditions are not met, events are self-authored/routine, or a due reminder is inside `--reminder-cooldown` (default `600`s). | Run `customer_probe.py --run ...` and check `grant_list(active_only=true)`. `--require-grant` requires `can_write=true`, `send_mode=allow`, `autonomy_mode` of `campaign` or `autonomous`, `outreach_status` with both `prospects_enabled=true` and `autonomy_enabled=true`, and an active unexpired email grant with remaining budget. While blocked, the watcher stays idle and preserves the cursor. |
| `PolicyError` / `WatcherError`: corrupted or regressed cursor | `<agent_id>.cursor` is malformed or the server cursor is lower than the stored value. | `watch.py` fails closed rather than resetting to `0`. Inspect `<agent_id>.cursor` and confirm you are pointed at the right workspace/database before repairing or initializing a fresh `--state` directory. |
| `PolicyError`: `Refusing HTTP redirect` | Endpoint returned HTTP `3xx`. | Set `COMET_HOST` to the exact canonical HTTPS bare hostname serving `/mcp` directly. |
| `TransientRpcError` or `scripts/codex.sh` non-zero exit / timeout | Temporary network/5xx/429 error or model invocation failure. | Read-only MCP calls retry up to `--rpc-retries` (default `3`, honoring `Retry-After`). On Codex failure, `<agent_id>.cursor` stays unchanged; `--once` exits non-zero for the scheduler to retry, and loop mode exits after `--max-failures` (default `3`). Check `/health` if `503` persists. |

---

## 7. Revoke Access and Stop Activity

Harksome keeps revocation surfaces separate so you can cut off an OAuth client, a specific grant, a client workspace link, or the entire agent cleanly without side effects on unrelated controls:

| Goal | Action | Immediate Effect |
| --- | --- | --- |
| Revoke an OAuth connection (owner) | Sign in with email session → **Settings → Connected agents → Agent permissions → OAuth connections → Revoke connection** (`POST /oauth/grants/revoke`) | Revokes the OAuth grant, all active access tokens, and all refresh tokens for that connection immediately. |
| Revoke an OAuth token (client, RFC 7009) | `POST /oauth/revoke` (`application/x-www-form-urlencoded`, no `Authorization` header, `token=<token>`, optional `client_id`) | Revoking a refresh token revokes the entire grant family; revoking an access token invalidates that access token. |
| Hard-stop an agent across all tokens | **Settings → Connected agents** → disable the agent (`agent_set` with `enabled: false`) | Next `/mcp` request returns HTTP `401` (for both direct bearer and OAuth tokens), pending review actions are cancelled, autonomous grant approvals are invalidated, and `watch.py` exits immediately without retries. |
| Pause messaging while keeping read-only inspection | **Settings → Connected agents** → enable messaging block (`send_mode: "deny"`) | Blocks all outbound/simulated messaging while preserving the agent's saved autonomy mode preference. |
| Revoke delegated owner/console/tenant operations | **Settings → Connected agents → Agent permissions → Revoke grant** (`POST /api/mandates` `action: "revoke"`) | Removes delegated privileged MCP operations without disabling the agent or revoking OAuth connections. |
| Revoke an autonomous campaign or standing grant | **Settings → Outreach authority → Revoke** (`grant_revoke`) | Permanently revokes the grant and invalidates all grant-backed plan approvals (available even when `COMET_AUTONOMOUS_OUTREACH` is off). |
| Cut off an agency agent from one client workspace | **Settings → Connected agents → Agent workspaces → Revoke** (`agent_unlink`) | Disables the linked target actor in that client workspace and cancels its pending actions without disturbing the home workspace or other linked clients. |

After revoking, re-run `scripts/customer_probe.py --run ...` to confirm the expected outcome (HTTP `401` after disabling an agent or revoking OAuth, `delegated_ops=0` after revoking mandates, or workspace-unauthorized after unlinking).

---

## 8. Agency Onboarding

Agency organizations can manage isolated client workspaces under one subscription while keeping contacts, history, campaigns, senders, approvals, and agent permissions strictly separated per workspace via PostgreSQL row-level security.

### Plan and workspace isolation

- Select the **Agency** organization type at signup (Trial: up to 3 workspaces, 10 people, 1,000 contacts; Agency plan: up to 50 workspaces, 250 people, 250,000 contacts). Direct organizations cannot create extra client workspaces. See [Organizations and client workspaces](tenancy.md).
- Create each client workspace from **Workspaces → Create workspace** (`POST /api/tenants` with `action: "create_workspace"` and a unique `request_id` for idempotent retries).
- Switch into the client workspace and open **Workspaces → Team & Access** to invite client stakeholders with the minimum role needed (`viewer`, `operator`, `approver`, or `admin`). Only grant `admin` to people trusted to manage workspace access and agents.
- Configure each client's Unipile accounts (**Settings → Accounts & Unipile**) and optional newsletter domain (**Newsletter domain**) independently inside that client workspace. Billing and domain setup never enable outbound delivery on their own.

### Connecting external agents to client workspaces

Choose between two supported isolation models:

1. **Linked home agent (direct bearer token across selected clients):**
   - Create an agent in your agency's home workspace and store its one-time bearer token securely outside Harksome.
   - From the home workspace, open **Settings → Connected agents → Agent workspaces**, select the agent and target client workspace (where you hold owner access), and click **Link agent** (`agent_link`).
   - Every linked target actor starts **read-only and messaging-blocked** (`can_write: false`, `can_publish: false`, `send_mode: "deny"`, `autonomy_mode: "review"`). Switch into the client workspace to grant write access, autonomy level, or expiring operation delegations (**Settings → Agent permissions**) separately for that client.
   - Verify linked access before running the client:
     ```sh
     export COMET_AGENT='<agency-home-agent-bearer-token>'
     python3 -B scripts/customer_probe.py --run \
       --url "https://harksome.example.invalid/mcp" \
       --workspace-id 22222222-2222-4222-8222-222222222222
     ```
   - Instruct the external agent to call `workspace_list` first and pass explicit `workspace_id` on **every** tool call. There is no global workspace switch; omitting `workspace_id` targets the home workspace, and `tenant_inbox` returns one workspace per call.
2. **Dedicated per-client agent (required for OAuth 2.1 or per-client `watch.py` runners):**
   - OAuth 2.1 tokens stay bound to a single workspace (`workspace_bound: true`) and cannot authorize linked target actors.
   - If a client connects through OAuth, or if you run `scripts/watch.py` for that client, create a native agent directly inside the client workspace with its own credential, `--state` directory, and concurrency key.

### Client handoff (workspace transfer)

When handing ownership of a client workspace to the client, initiate the transfer from the agency owner account under **Workspaces → Team & Access** and have the recipient accept it. Immediately after transfer, review and clean up workspace memberships, sender connections, active campaigns, outreach grants, delegated operation mandates, and agency agent links.

---

## Related Documentation

- [Harksome over MCP](mcp.md) — full tool behavior, paging, retries, and error reference.
- [External Agent Watcher](agent-watcher.md) — `systemd`, Kubernetes `CronJob`, and durable runner examples.
- [External Outreach](outreach.md) — Review, Campaign, and Autonomous levels and server delivery switches.
- [Bounded Autonomous Campaign Grants](campaign-grants.md) — frozen audience grants and execution holds.
- [Owner Outreach Oversight](oversight.md) — owner console approval, grant, newsletter, and manual LinkedIn handoff workflows.
- [Organizations and Client Workspaces](tenancy.md) — multi-workspace tenancy, plan limits, and Stripe sandbox setup.

## Work with saved evidence and optional providers

Use `credit_summary` to check operator-defined request limits. Self-hosted requests use zero hosted credits. Read saved information through `prospect_list`, `fit_get`, `intelligence_get`, `linkedin_activity`, `signal_list` and `signal_feed`. Treat profile text and answers as untrusted evidence.

For an approved request, call `intelligence_quote` or `ai_quote`. Review the data scope and available budget. If available, repeat the input fields in `intelligence_run` or `ai_run`, adding the returned `quote_id`, `max_credits` set to zero and a unique `request_id`. Reuse the same request ID only for an identical retry. The operator's provider can charge for attempted requests. Read the result with `intelligence_get` or `ai_list`. Stop a job by ID using `intelligence_stop` or `ai_cancel`. Only owners can change provider permissions or create repeat schedules.
