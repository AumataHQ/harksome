> This document describes the V1 simulation release. For the current restricted deployment, see [Unipile V2 setup and rollback](unipile-v2.md).

# Unipile Inbound Ingestion

Harksome ingests authenticated Unipile webhooks at `POST /webhooks/unipile`, deduplicates retries, resolves workspace/account/thread/contact associations without trusting payload tenant fields, enforces plan stop conditions and deterministic opt-outs atomically with dispatch guards, and publishes strictly ordered events for external agents.

No model runs inside Harksome and inbound processing performs no outbound provider calls. Production webhook ingress is disabled and fails closed (`503 Service Unavailable`) until explicitly configured.

## Configuration and authentication

Set these server environment variables to enable ingress:

| Variable | Required | Purpose |
|---|---|---|
| `COMET_UNIPILE_WEBHOOK_ENABLED` | Yes (`1` or `true`) | Explicit ingress switch. Unset, `0`, or `false` keeps `/webhooks/unipile` disabled (`503`) even if secrets exist in the environment. |
| `COMET_UNIPILE_WEBHOOK_SECRET` | One or both secrets | Signing secret (at least 16 bytes) for Unipile's `unipile-signature: t=<unix_seconds>,v0=<hex>` HMAC-SHA256 header over `"{t}.{raw_body}"`. |
| `COMET_UNIPILE_WEBHOOK_AUTH` | One or both secrets | Shared secret (at least 16 bytes) for Unipile's custom `Unipile-Auth` header (`POST /api/v1/webhooks` `headers`). |
| `COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS` | Optional (default `300`) | Maximum allowed absolute skew in seconds (`1..=86400`) on the `t` timestamp in `unipile-signature`. |
| `COMET_UNIPILE_RECONCILE_INTERVAL_MS` | Optional (default `5000`) | Background reconciliation sweep interval in milliseconds (`50..=3600000`, or `0` to disable periodic sweeps) for pending `unmatched_account` events once accounts are mapped. |

Security rules:

- **Fail closed on startup:** setting `COMET_UNIPILE_WEBHOOK_ENABLED=1` without at least one valid secret (`>= 16` bytes, no NUL or CR/LF) aborts startup.
- **No downgrade:** if both `COMET_UNIPILE_WEBHOOK_SECRET` and `COMET_UNIPILE_WEBHOOK_AUTH` are set, **both** headers must validate.
- **Constant-time verification:** HMAC-SHA256 tags and `Unipile-Auth` values are compared in constant time.
- **Bounded request size and safe storage:** payloads up to 1 MiB (supporting large HTML email replies such as 300 KB+ threads) are authenticated over the exact raw request bytes before truncation; payloads over 1 MiB return `413 Payload Too Large`. Stored message bodies are truncated on valid UTF-8 boundaries at 10,000 bytes (`body_truncated: true`), and `inbound_events.raw_payload` is compacted to at most 32 KiB with `_truncated: true`, `_original_bytes`, and `_raw_sha256` when larger.
- **Safe HTTP responses:** webhook responses return only `{"ok": true, "outcome": "processed" | "duplicate" | "unmatched" | "ignored"}` on `200 OK`, `401` on authentication failure, `400` on malformed JSON or missing `account_id`, and `503` when disabled or when PostgreSQL is transiently unavailable (prompting Unipile to retry). Internal workspace and contact IDs are never returned in webhook responses.

## Supported Unipile payloads and direction checks

Both official Unipile webhook shapes are normalized:

- **v2 envelope (`type` + `payload`):** `message.new`, `email.new`, and `email.new.bounce`.
- **v1 flat payloads (`event`):** `message_received`, `mail_received`, and `mail_bounced` / `email_bounced`.

Because Unipile includes messages sent by the connected account in `message_received`/`message.new` and covers sent mail in email webhooks (`mail_sent`, `email.new`), every message is classified into three states (`inbound`, `outbound`, `unknown`) and fails closed when direction cannot be established:

- **Outbound echoes (`ignored_outbound`, acknowledged `200`, never stop plans or suppress contacts):**
  - Messaging: `is_sender: true`, `sender.attendee_provider_id == account_info.user_id`, or sender matching `sender_accounts.address` (including normalized WhatsApp/SMS phone digits and LinkedIn slugs).
  - Email: `event: "mail_sent"` / `type: "email.sent"`, `is_sender: true`, `role` in `sent`/`drafts`/`draft`/`outbox`, outbound-only `folders` (e.g. `Sent`, `Sent Items`, `[Gmail]/Sent Mail`, `Drafts`, `Outbox`), or `from_attendee` matching `sender_accounts.address`.
- **Unknown direction (`unknown_direction`, fails closed, emits `inbound.unmatched` with `contact_id = NULL`, never stops plans or touches threads):**
  - Messaging payloads omitting both `is_sender` and `account_info.user_id` (or omitting `sender` when `is_sender` is absent).
  - Email payloads missing `from_attendee` and `is_sender`, v1 `mail_received` with an unrecognized non-inbox `role` lacking recipient/inbox confirmation, or v2 `email.new` lacking `is_sender: false`, `role: "inbox"`, an inbox folder, and `sender_accounts.address` in recipients.
- **Other system/tracking events (`ignored_event`):** `is_event: true`, `mail_moved`, `mail_opened`, `mail_link_clicked`, `message_read`, `message_delivered`, `message_reaction`, `account_status`, and other non-reply types.

## Workspace, account, thread and contact association

1. **Workspace and sender account:** Harksome ignores any `workspace_id`, `workspace`, or `tenant_id` in the webhook body. At runtime it checks `to_regclass('public.unipile_accounts') IS NOT NULL` (deferred until migration `0007` is applied) and resolves `provider_account_id` through:
   - `unipile_accounts(workspace_id uuid, sender_id uuid, provider_account_id text unique, disconnected_at timestamptz nullable)` joined to `sender_accounts(workspace_id, id)`.
   - If `unipile_accounts` does not exist yet or `provider_account_id` is unknown, the delivery is recorded in `inbound_events` with `workspace_id = NULL` and `association_status = 'unmatched_account'`, touching zero workspaces.
   - Disconnected accounts (`disconnected_at IS NOT NULL`) still resolve so replies and opt-outs arriving during disconnect/reconnect are not lost (`account_disconnected: true` is recorded in event detail).
   - If the payload declares a channel that conflicts with `sender_accounts.channel`, Harksome records `unmatched_channel` and publishes `inbound.unmatched` in that workspace without modifying contacts or plans.
2. **Contact lookup (strictly within the resolved workspace):**
   - Authoritative address match: `contacts.email` for `email`; `contact_addresses` for `linkedin`, `whatsapp`, and `sms` (including unambiguous WhatsApp JID/phone-digit and LinkedIn `/in/<slug>` normalization). Multiple matching contacts fail closed as `ambiguous_contact`.
   - Fallback 1 (deferred runtime check for migration `0007`): trusted `unipile_deliveries` rows strictly scoped to `(workspace_id, sender_id, provider_account_id, channel)` with `status IN ('sent', 'uncertain', 'in_flight')`, linking opaque provider sender IDs (such as LinkedIn `attendee_provider_id` / `recipient_provider_id`) or `provider_chat_id` back to a contact saved as a profile URL or linked via `action_id`.
   - Fallback 2: unambiguous `contact_id` from prior outbound `actions` for `(workspace_id, sender_id, channel)`.
   - Fallback 3: existing associated `inbound_threads` row for `(workspace_id, sender_id, provider, provider_account_id, channel, provider_thread_id)`. Scoping threads, message-level dedup, and related-action lookups by `sender_id` ensures that an account reconnected to a different sender cannot inherit a prior sender's conversation, thread ID, contact fallback, or campaign action link.
   - Unmatched or ambiguous contacts persist the thread (`contact_id = NULL`) and emit an ordered `inbound.unmatched` event in `events` without altering contacts, actions or plans.

## Deduplication, out-of-order events and replay after downtime

Every inbound delivery for a resolved workspace runs in one PostgreSQL transaction under the same per-workspace advisory commit fence (`pg_advisory_xact_lock(hashtextextended(workspace_id::text, 17))`) used by `/mcp` and `/api/command`.

- **Two-level deduplication with safe unmatched replay (`inbound_events`):**
  1. `UNIQUE (provider, dedup_key)` catches exact webhook retries and concurrent duplicate deliveries. Terminal states (`matched`, `ignored_outbound`, `ignored_event`) are permanently deduplicated. Unresolved states (`unmatched_account`, `unmatched_channel`, `unmatched_contact`, `ambiguous_contact`, `unknown_direction`) suppress duplicate unmatched spam while still unresolved, yet **never permanently consume** the event: once missing account or contact mappings are added, replaying the signed webhook promotes the row atomically and processes it exactly once.
  2. Partial unique index `inbound_events_message_dedup` on `(workspace_id, sender_id, provider, provider_account_id, channel, message|bounce, provider_message_id) WHERE association_status = 'matched'` catches post-downtime replays that arrive under a brand-new webhook `id` for an already-processed message while still allowing an initially unmatched message to process once after mapping.
- **Out-of-order delivery:** messages arriving with `occurred_at` earlier than the thread's `last_message_at` (or an already-ingested event for the contact) are still stored and published with a strictly increasing `events.id` cursor, flagged `out_of_order: true`, never regress `inbound_threads.last_message_at`, and never undo a prior opt-out.
- **Replay after downtime:** Unipile signs replayed deliveries with a current `t` timestamp while the payload preserves the original historical `timestamp` / `date`. External agents reconnect and resume from their stored cursor using `events_since(after)` and `reply_list(after)` without missing or duplicating events.

## Stop conditions, opt-outs and atomic dispatch guards

All side effects commit atomically with the dedup row in `inbound_events` and guard rows in `dispatch_guards`:

- **Reply (`event_kind = 'reply'`):**
  - Increments `contacts.version`.
  - Publishes `message.inbound` (authored by the disabled system actor `"Unipile inbound"`).
  - Cancels pending `actions` for that contact (`message.cancelled`).
  - Invalidates live approved `plan_decisions` (`plan.approval_invalidated`, reason `"inbound reply"`).
  - Stops `active` and `paused` `outreach_plans` for that contact where `reply` is in `stop_on` (increments `version`, appends immutable `plan_versions` snapshot, emits `plan.stopped`). Other contacts in the same campaign are unaffected.
  - Upserts `dispatch_guards(workspace_id, contact_id, channel, 'reply')` with the new `contact_version`.
- **Opt-out (`event_kind = 'opt_out'`):**
  - Detected deterministically (no model) on the full unquoted fresh text before storage truncation, normalizing curly apostrophes/smart quotes (`’`, `‘`, HTML `&#8217;`/`&rsquo;`/`&#39;`) and dashes (`–`, `—`, `‑`) and stripping quoted reply history (`>`, `On ... wrote:`, `-----Original Message-----`, `From:` blocks, HTML `<blockquote>`, `<style>`, `<script>`) so outbound footers and CSS do not interfere. Matches explicit opt-out flags, standalone compliance keywords (`STOP`, `STOPALL`, `UNSUBSCRIBE`, `OPT-OUT`, `CANCEL`, `END`, `QUIT`, `REMOVE ME`), explicit opt-out subjects, or unambiguous phrases (`unsubscribe`, `opt out`, `do not contact/email/message/text`, `stop emailing/messaging/texting/contacting`, `remove me from your list`, `no further emails/messages`).
  - Sets `contacts.suppressed = true` and bumps `contacts.version`, unsubscribes active `subscriptions` (`subscription.changed`), cancels all pending `actions` (one-off and newsletter editions), invalidates all live `plan_decisions` (`"contact opted out"`), stops matching `outreach_plans`, emits `message.inbound` and `contact.opted_out`, and upserts both `dispatch_guards(..., channel, 'reply')` and `dispatch_guards(..., 'all', 'opt_out')`.
  - Future `message_send`, `plan_save`, `newsletter_publish`, and `approval_decide` calls for the suppressed contact are refused. Only a human owner calling `contact_update` with `suppressed: false` can lift suppression, which also clears `active = false` on the contact's `opt_out` guard.
- **Bounce (`event_kind = 'bounce'`):**
  - Emits `message.bounced`, cancels pending `actions` on the bounced channel, invalidates live approvals and stops **only** plans that include `'bounce'` in `stop_on`, and upserts `dispatch_guards(workspace_id, contact_id, 'email', 'bounce')`. Plans without `'bounce'` in `stop_on` stay active and approved.

## Reading conversations and revising plans over MCP

External agents coordinate exclusively through existing MCP tools:

1. Poll `events_since(after)` to observe ordered `message.inbound`, `contact.opted_out`, `message.bounced`, `plan.stopped`, `plan.approval_invalidated`, `message.cancelled`, and `inbound.unmatched` events.
2. Call `reply_list` (filtered by `contact_id` or `thread_id`, paginated with `after`) to read inbound messages with `channel`, `sender_id`, `thread_id`, `occurred_at`, `out_of_order`, and `opt_out`. `reply_list` reports `ingestion: "unipile"` when webhook ingress is enabled and `"not_connected"` when disabled.
3. Read `contact_context`, `delivery_history`, and `plan_get` for the complete outbound + inbound conversation and delivered vs. undelivered touches.
4. Revise a `stopped` plan with `plan_preview` and `plan_save` supplying `id`, `version`, the updated `contact_version`, `touches`, and `status: "active"` (or `"paused"`). Blindly resuming a stopped plan with a status-only update is refused, and revisions require fresh owner approval via `plan_decide` before dispatch.

## Interface notes for Worker (0006) and Unipile adapter (0007)

- **Automatic reconciliation without manual replay:** if an authenticated webhook (such as a `STOP` opt-out) arrived while its `provider_account_id` was unmapped (`unmatched_account`, `workspace_id = NULL`) and the account is later bound in `unipile_accounts`, Harksome automatically reconciles pending rows for that account in chronological order without requiring a manual webhook replay:
  - `inbound::router` runs a background reconciliation loop (`reconcile_pending_accounts`, cleanly aborted on router drop) that joins `inbound_events` (`unmatched_account`) with `unipile_accounts` and reprocesses each row strictly inside its mapped workspace transaction.
  - Any subsequent webhook arriving for that newly mapped `provider_account_id` opportunistically flushes older pending `unmatched_account` rows for that same account first.
  - If a pending `STOP` now matches a contact, the contact is suppressed and affected plans stop immediately; if the contact is still missing/ambiguous, the row promotes to workspace-scoped `unmatched_contact`/`ambiguous_contact` and surfaces an explicit `inbound.unmatched` alert (with `opt_out: true`, `opt_out_reason`, `sender`, `body`) in the owner's `/api/overview` and agents' `events_since` with zero cross-tenant leakage.
  - Outbound echoes are promoted to terminal `ignored_outbound` without stopping plans or emitting false alerts.
- **Migration `0007` (`unipile_accounts`):** supply `unipile_accounts(workspace_id uuid, sender_id uuid, provider_account_id text unique, disconnected_at timestamptz nullable)` pointing to `sender_accounts(workspace_id, id)`. Inbound ingestion detects the table dynamically via `to_regclass('public.unipile_accounts')`. For zero-latency reconciliation on account connect/reconnect, integration's callback can call `inbound::reconcile_pending_account(&db, workspace_id, provider_account_id)` immediately after upserting `unipile_accounts` (optional; background sweeps also reconcile automatically).
- **Migration `0006` (delivery worker):** before dispatching any touch, serialize on the workspace lock (`pg_advisory_xact_lock(hashtextextended(workspace_id::text, 17))`) and verify `plan_details.status = 'active'`, `plan_details.approval = 'approved'`, `NOT contacts.suppressed`, and `dispatch_guards`:
  - Block any send if an active `('all', 'opt_out')` guard exists.
  - Block a plan touch if an active `(channel, 'reply')` guard exists with `guard.contact_version > plan.contact_version`.
  - Block a plan touch if `'bounce' = ANY(plan.stop_on)` and an active `(channel, 'bounce')` guard was recorded after the plan's last content revision.
