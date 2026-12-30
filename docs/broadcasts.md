# Opt-In Email Newsletter Broadcasts (Resend)

Harksome implements real opt-in email newsletter broadcasts in `crate::crm::broadcast` (`src/broadcast.rs`, `migrations/0012_broadcasts.sql`). Broadcasts are strictly separate from simulated newsletters (`editions` and `actions` in `src/newsletters.rs`) while sharing the same `contacts`, `subscriptions`, `events`, `system_actors`, and `dispatch_guards` tables.

All real sending is **OFF by default** and fails closed on missing or malformed configuration.

## Runtime Safety Gates

Every environment variable below is evaluated fail-closed on each authorization and worker tick:

| Variable | Required value | Effect |
|---|---|---|
| `COMET_RESEND_DELIVERY` | Exact `enabled` | Master switch for broadcast authorization and Resend dispatch. Default OFF. |
| `COMET_NEWSLETTER_WORKSPACE` | Exact 36-char workspace UUID | Workspace allowed to authorize and send broadcasts. |
| `COMET_NEWSLETTER_BROADCASTS` | Exact `enabled` | Enables sending to real opted-in subscribers beyond the test address. **Default OFF.** |
| `COMET_NEWSLETTER_TEST_RECIPIENT` | Single exact email address (no wildcards) | Sole recipient allowed when `COMET_NEWSLETTER_BROADCASTS` is not `enabled`. |
| `COMET_RESEND_FROM` | Verified bare `addr@domain` | Sender address passed in `crate::resend::Message.from`. Required at dispatch. |
| `COMET_PUBLIC_URL` | `https://...` (or loopback `http://127.0.0.1\|localhost\|[::1]`) | Base origin used to construct `{COMET_PUBLIC_URL}/unsubscribe/{unsub_token}`. Required at dispatch. |

Configure a sending key and signed webhook using the [Resend setup guide](resend.md). Check `outreach_status.resend_ready` before requesting approval.

### Two-Stage Protection Against Accidental Prospect Sends

1. **Authorization gate**: `newsletter_authorize` (`approve: true`) requires a human owner token, `COMET_RESEND_DELIVERY=enabled`, and `COMET_NEWSLETTER_WORKSPACE == workspace_id`. It records `prospect_outreach_authorized` from the runtime value of `COMET_NEWSLETTER_BROADCASTS` at approval time.
2. **Dispatch gate**: Before claiming each recipient, `tick()` rechecks `COMET_RESEND_DELIVERY`, `COMET_NEWSLETTER_WORKSPACE`, `COMET_RESEND_FROM`, `COMET_PUBLIC_URL`, and `crate::resend::configured()`. A non-test recipient is dispatched **only** if both `COMET_NEWSLETTER_BROADCASTS=enabled` at dispatch time **and** `prospect_outreach_authorized=true` at authorization time. Otherwise that recipient is marked `blocked` and `crate::resend::send` is never called. Flipping `COMET_NEWSLETTER_BROADCASTS=enabled` later never retroactively sends editions that were authorized in test-recipient-only mode.

## Authority & Permissions

Broadcasts never expand agent authority:

- **MCP tools** (`broadcast::tools()`): exposes **only** `newsletter_schedule`, `newsletter_report`, and `newsletter_cancel`. `newsletter_authorize` is never exposed over MCP.
- **Agents (`!human`)**:
  - `newsletter_schedule` and `newsletter_cancel` require `can_publish = true` and `send_mode != "deny"`.
  - `newsletter_report` requires `can_publish = true`.
  - Even when `send_mode = "allow"`, scheduling **always** creates an edition in `pending_authorization`. Agents cannot self-authorize.
  - `newsletter_authorize` always returns `Human authority required` for non-human actors.
- **Human owners (`human = true`)**:
  - May call all four commands via `/api/command`.
  - Even owner-scheduled editions start in `pending_authorization` and require an explicit `newsletter_authorize` call against the exact edition.
  - Rejecting (`approve: false`) works even while `COMET_RESEND_DELIVERY` is OFF.
  - If an agent scheduled an edition and later had `can_publish` revoked, was disabled, or had `send_mode` set to `deny`, owner approval is refused.

## API Schema

### `newsletter_schedule` (MCP + Owner API)

Snapshots all currently eligible subscribers for `topic`, computes an immutable `content_sha256`, and creates one `broadcast_editions` row plus one `broadcast_deliveries` row per recipient in `status = 'pending'`.

Eligibility requires:
- `subscriptions.subscribed = true` for `(workspace_id, contact_id, topic)`
- `contacts.suppressed = false`
- No active `dispatch_guards` row (`channel IN ('all', 'email')`, `reason = 'opt_out'`)
- No matching row in `ses_suppressions(workspace_id, email)` (`hard_bounce` or `complaint`, migration `0013`). Transient/soft bounces recorded only as `broadcast_deliveries.status = 'bounced'` (without an `ses_suppressions` row) do not permanently suppress the contact.

Each snapshotted recipient also captures `contacts.version`, `subscriptions.updated_at`, and the workspace `snapshot_event_id` so an unsubscribe followed by a later resubscribe can never auto-resurrect a stale scheduled edition.

If the eligible audience is empty or exceeds `max_recipients`, the transaction fails atomically and creates nothing.

**Arguments** (`additionalProperties: false`):

| Field | Type | Required | Constraints |
|---|---|---|---|
| `request_id` | string | MCP required | 1–128 chars (idempotency key handled by `crm::run`) |
| `topic` | string | Yes | 1–80 bytes, lowercased, no control chars |
| `subject` | string | Yes | 1–300 bytes, single line, safe placeholders only |
| `body` | string | Yes | 1–20,000 bytes, plain-text template |
| `heading` | string | No | Up to 200 bytes, single line, safe placeholders only |
| `preheader` | string | No | Up to 200 bytes, single line, safe placeholders only |
| `scheduled_at` | string | Yes | RFC 3339 timestamp |
| `max_recipients` | integer | Yes | `1..=10000` |

**Response**:

```json
{
  "id": "uuid",
  "topic": "weekly",
  "subject": "Weekly update for {{first_name}}",
  "heading": "Weekly Notes",
  "preheader": "",
  "scheduled_at": "2031-04-15T14:00:00Z",
  "status": "pending_authorization",
  "recipients": 42,
  "excluded_by_suppression": 3,
  "content_sha256": "64-hex-sha256",
  "requires_owner_authorization": true
}
```

### `newsletter_authorize` (Human Owner API Only)

Authorizes or rejects an exact edition in `pending_authorization`.

**Arguments** (unknown keys rejected):

| Field | Type | Required | Constraints |
|---|---|---|---|
| `id` | uuid | Yes | Target `broadcast_editions.id` |
| `approve` | boolean | No (default `true`) | `true` authorizes, `false` rejects |
| `content_sha256` | string | Yes for approval | Must equal the edition's `content_sha256` |
| `reason` | string | No | Up to 500 bytes (recorded on rejection) |

On approval, every pending recipient is rechecked against live `contacts.suppressed`, `contacts.version`, `contacts.email`, `subscriptions.subscribed`, `subscriptions.updated_at` (plus post-snapshot unsubscribe events/deliveries to prevent unsubscribe+resubscribe resurrection), `dispatch_guards`, and `ses_suppressions` (`hard_bounce`/`complaint`). Stale, suppressed, or opted-out recipients move to `skipped`; eligible recipients move to `queued`. If zero eligible recipients remain, authorization fails.

### `newsletter_cancel` (MCP + Owner API)

Cancels an edition in `pending_authorization`, `authorized`, or `sending`. All `pending` and `queued` deliveries become `cancelled`. Deliveries already `dispatching`, `accepted`, or finalized are left intact so truth is preserved.

**Arguments** (`additionalProperties: false`): `request_id` (MCP required), `id` (uuid, required), `reason` (optional string, up to 500 bytes).

### `newsletter_report` (MCP + Owner API, Read-Only)

- With `id`: returns the edition metadata, aggregate `counts` (`total`, `sent`, `pending`, `queued`, `dispatching`, `accepted`, `delivered`, `bounced`, `complained`, `unsubscribed`, `failed`, `unknown`, `rejected`, `cancelled`, `skipped`, `blocked`, `opened`, `clicked`), paged `deliveries` (ordered by `id`, paginated with `after_id` and `limit` 1–100), and `runtime` gate summary. Raw `unsub_token` values are never exposed in reports.
- Without `id`: lists workspace editions ordered by `id` with optional `topic` and `status` filters, `after_id`, `limit` (1–100), per-edition `counts`, and `runtime`.

## Safe Templates, HTML Escaping & Per-Recipient Split

- **Allowed placeholders**: `{{name}}`, `{{first_name}}`, `{{company}}`, `{{email}}`, `{{topic}}` (plus `{{unsubscribe_url}}` in `body` only). Unknown placeholders, unclosed `{{`, stray `}}`, and control characters in single-line headers are rejected at schedule time.
- **Immutable rendering inputs**: Template fields render strictly from the snapshotted `contact_name`, `contact_company`, and `recipient` stored on `broadcast_deliveries`.
- **Escaped HTML**: Raw HTML is never accepted. All literal text and substituted contact fields are HTML-escaped (`&`, `<`, `>`, `"`, `'`) into `<p>`/`<br>` paragraphs so neither agent prompts nor untrusted CRM fields can inject scripts or markup.
- **Visible unsubscribe**: Every rendered email appends a visible unsubscribe footer in both plain text (`Unsubscribe: {unsubscribe_url}`) and HTML (`<a href="...">Unsubscribe</a> (...)`), and passes `unsubscribe_url` on `crate::resend::Message`.
- **Per-recipient split**: Each subscriber has its own `broadcast_deliveries` row, unique `id` (`delivery_id`), unique `unsub_token`, and individual `crate::resend::send` call with a single address in `to`.

## Durable Delivery Worker (`broadcast::tick`)

`pub(crate) async fn tick(db: &PgPool) -> Result<()>` runs inside the background worker:

1. **Fast idle path**: One indexed `EXISTS` query returns `Ok(())` immediately when nothing is due or in-flight.
2. **Stale lease recovery**: Any row in `status = 'dispatching'` past `lease_until` (e.g., worker crash mid-send) transitions directly to `status = 'unknown'` and is **never retried automatically**.
3. **Recheck & durable claim**: Under the per-workspace advisory transaction lock (`fence`), `tick()` locks the edition and delivery `FOR UPDATE`, rechecks live consent, anti-resurrection (`subscriptions.updated_at` + post-snapshot unsubscribe events/deliveries), suppression, contact version, email, `ses_suppressions` (`hard_bounce`/`complaint`), and runtime gates, then commits `status = 'dispatching'` with a 90-second `lease_id`/`lease_until` **before** calling `crate::resend::send`.
4. **Outcome handling**:
   - `Outcome::Accepted(provider_message_id)` -> `status = 'accepted'`, stores `provider_message_id` and `sent_at`.
   - `Outcome::Rejected(reason)` -> `status = 'failed'`, never retried automatically.
   - `Outcome::Throttled` -> returns to `status = 'queued'` with exponential `next_attempt_at` backoff (`30s, 60s, 120s, 240s, 480s`, up to 5 attempts) and stops further sends in the current tick. Consent and runtime gates are rechecked before every retry.
   - `Outcome::Unknown` (or send timeout past 20s) -> `status = 'unknown'`, **never retried automatically**.
5. **Edition settlement**: Once zero deliveries remain in `pending`, `queued`, or `dispatching`, an `authorized`/`sending` edition transitions to `completed` and emits `broadcast.completed`.

## Shared `broadcast_deliveries` Contract (Resend Events & Unsubscribe)

Migration `migrations/0012_broadcasts.sql` defines `broadcast_deliveries` with the columns shared with the Resend webhook and unsubscribe handler:

- `workspace_id uuid NOT NULL`
- `id uuid PRIMARY KEY DEFAULT gen_random_uuid()` (`delivery_id`)
- `contact_id uuid NOT NULL`
- `edition_id uuid NOT NULL`
- `recipient text NOT NULL`
- `topic text NOT NULL`
- `status text NOT NULL` (`pending`, `queued`, `dispatching`, `accepted`, `delivered`, `bounced`, `complained`, `unsubscribed`, `failed`, `unknown`, `rejected`, `cancelled`, `skipped`, `blocked`)
- `provider_message_id text` (nullable, indexed)
- `unsub_token uuid NOT NULL UNIQUE DEFAULT gen_random_uuid()`
- `opened_at timestamptz` (nullable)
- `clicked_at timestamptz` (nullable)

Database immutability triggers prevent modifying edition content/schedule/hash or delivery recipient snapshots/`unsub_token`, while allowing webhook updates to `status`, `provider_message_id`, `opened_at`, `clicked_at`, `reason`, and `updated_at`.
