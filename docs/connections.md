# Human-Operated LinkedIn Invitations and V2 Relation Webhooks

Harksome supports human-operated LinkedIn connection invitations alongside signed Unipile V2 `relation.new` acceptance ingestion without automating LinkedIn connection requests or remote sends.

- **Agents prepare drafts and inspect status over MCP:** `linkedin_invitation_prepare` creates or revises an invitation draft (`note_draft`, optional post-acceptance `message_draft`, rationale) and generates a safe manual `https://www.linkedin.com/in/.../` link. `linkedin_connection_list` reports current invitation state, timeline event IDs, and live suppression/opt-out status.
- **No automated invitation or remote sends:** Harksome makes zero outbound provider calls from this module. The human owner opens the generated LinkedIn link manually, sends the invitation on LinkedIn, and records outcomes via the owner API (`linkedin_invitation_record`).
- **Signed Unipile V2 `relation.new` ingestion:** `POST /webhooks/unipile/relations` stays disabled (`503 Service Unavailable`) unless explicitly enabled with `COMET_UNIPILE_RELATION_ENABLED=1` and a signing secret (`COMET_UNIPILE_RELATION_SECRET`). Matched acceptances update only existing `sent` invitations in the same workspace and sender account by exact canonical LinkedIn member ID. Unrelated profiles are discarded before any database write.

---

## Lifecycle and Commands

| Command | Surface | Authority | Purpose |
| --- | --- | --- | --- |
| `linkedin_invitation_prepare` | MCP (`/mcp`) & Owner (`/api/command`) | Agent (`can_write`) or Owner | Create a `prepared` invitation draft and manual LinkedIn profile link, or revise an existing `prepared` draft by `id` + `version`. |
| `linkedin_connection_list` | MCP (`/mcp`) & Owner (`/api/command`) | Any enabled actor | List invitations and acceptance status in the workspace, filtered by `contact_id`, `sender_id`, or `status`, paginated by `after_id`. |
| `linkedin_invitation_record` | Owner API (`/api/command`) only | Human owner only | Record manual owner outcomes: `sent`, `declined`, `cancelled`, or `accepted`. Never exposed on `/mcp`. |

### State Machine

- `prepared` -> `sent` | `cancelled` | `accepted` (via human owner `linkedin_invitation_record`)
- `sent` -> `accepted` (via signed Unipile V2 `relation.new` webhook or human owner `linkedin_invitation_record`) | `declined` | `cancelled`
- `accepted`, `declined`, `cancelled` are terminal.

At most one active (`prepared`, `sent`, or `accepted`) invitation may exist per `(workspace_id, sender_id, contact_id)` and per `(workspace_id, sender_id, canonical_member_id)`. After an invitation is `declined` or `cancelled`, a fresh invitation can be prepared while preserving history.

### Canonical LinkedIn Member IDs and Manual Links

- Contact LinkedIn endpoints remain owner-controlled via `contact_address_set`.
- Every invitation stores a validated canonical LinkedIn member ID (`ACo...`, `ACw...`, `ADo...`, or `AE...`; optional `urn:li:fsd_profile:` / `urn:li:fs_miniProfile:` prefixes are stripped while preserving exact case).
  - If `contact_addresses(channel = 'linkedin')` already stores a canonical member ID, `member_id` is optional (and must match if supplied).
  - If `contact_addresses(channel = 'linkedin')` stores a profile URL (`https://www.linkedin.com/in/<slug>/`) or public slug, `linkedin_invitation_prepare` requires the canonical `member_id` so webhook ingestion can match strictly by canonical member ID rather than mutable slugs or display names.
- `linkedin_url` is always generated strictly as `https://www.linkedin.com/in/<public_identifier>/` when a validated slug is known, or `https://www.linkedin.com/in/<canonical_member_id>/` otherwise.
- `note_draft` is capped at 300 characters (LinkedIn invitation note limit); `message_draft` is capped at 10,000 bytes for manual owner follow-up after acceptance.

---

## Signed Unipile V2 Relation Webhook (`POST /webhooks/unipile/relations`)

### Configuration

| Variable | Required | Purpose |
| --- | --- | --- |
| `COMET_UNIPILE_RELATION_ENABLED` | Yes (`1`) | Explicit route switch. Disabled (`503`) unless set to exact `1`. |
| `COMET_UNIPILE_RELATION_SECRET` | Yes when enabled | Signing secret (`>= 16` bytes, no NUL/CR/LF) for Unipile V2 `unipile-signature: t=<unix_sec>,v0=<hex>` HMAC-SHA256 verification over `"{t}.{raw_body}"`. |
| `COMET_UNIPILE_RELATION_MAX_SKEW_SECS` | Optional (default `300`) | Replay window in seconds (`1..=86400`), falling back to `COMET_UNIPILE_WEBHOOK_MAX_SKEW_SECS` if unset. |

If `COMET_UNIPILE_RELATION_ENABLED=1` is set without a valid `COMET_UNIPILE_RELATION_SECRET`, the route fails closed (`503 Service Unavailable`) and logs a sanitized diagnostic without printing secret values.

### Official Unipile V2 Event Format

Per Unipile API v2.0 documentation, new bi-directional LinkedIn connections emit the V2 Event Object with `type: "relation.new"` (replacing legacy V1 `new_relation`) signed via `unipile-signature`:

```json
{
  "id": "evt_01fictional0000000000000000",
  "created_at": "2031-03-04T12:00:00Z",
  "account_id": "acc_01fictional0000000000000",
  "account_provider": "LINKEDIN",
  "type": "relation.new",
  "payload": {
    "id": "ACoAAAFictionalTarget01",
    "provider_id": "ACoAAAFictionalTarget01",
    "public_identifier": "fictional-target",
    "full_name": "Fictional Target",
    "profile_url": "https://www.linkedin.com/in/fictional-target/"
  }
}
```

Because LinkedIn does not emit real-time connection-acceptance webhooks natively, Unipile polls relation lists at intervals (documented delays of up to 6–8 hours). If an owner manually records `accepted` before Unipile delivers `relation.new`, the late webhook is cleanly deduplicated (`already_accepted` / `"duplicate"`) without overwriting `owner_recorded` metadata or emitting duplicate timeline events.

### Matching, Deduplication, and Zero Unrelated Profile Retention

1. **Authentication and bounds:** Requests over 256 KiB return `413 Payload Too Large`; missing, duplicate, expired, or invalid `unipile-signature` headers return `401 Unauthorized`; malformed JSON, NUL bytes, or non-V2 envelopes missing `type`, `account_id`, or `payload` object return `400 Bad Request`.
2. **Non-relation or non-LinkedIn events:** Valid V2 events whose `type` is not `relation.new` (for example `follower.new` or `message.new`) or whose `account_provider` is not `LINKEDIN` return `200 OK {"ok": true, "outcome": "ignored"}` with zero database writes.
3. **Strict tenant & account resolution:** Payload fields such as `workspace_id` or `sender_id` are ignored. `account_id` is resolved strictly through active `unipile_accounts` (`disconnected_at IS NULL`, `status NOT IN ('disconnected', 'deleted')`) joined to `sender_accounts` (`channel = 'linkedin'`).
4. **Canonical member ID match only:** Harksome extracts the canonical LinkedIn member ID (`ACo...`/`ACw...`/`ADo...`/`AE...`) from `payload` (`member_id`, `provider_id`, `user_id`, `id`, including nested `relation`/`user` wrappers). Missing, non-canonical, or conflicting member IDs fail closed (`"ignored"`). Display names, emails, headlines, and `public_identifier` slugs are never used for matching.
5. **Existing `sent` invitation match only:** Inside the per-workspace advisory commit fence, Harksome matches ONLY an existing `linkedin_invitations` row in that exact `(workspace_id, sender_id, canonical_member_id)` with `status = 'sent'` (or `status = 'accepted'` for idempotent dedup). Unsent `prepared` drafts, `declined`/`cancelled` invitations, and unrelated LinkedIn connections are discarded before any database write (`"unmatched"`).
6. **No unrelated profile retention:** `linkedin_relation_events` requires non-null tenant-scoped foreign keys to `(workspace_id, invitation_id)` and `(workspace_id, contact_id)` and stores no raw webhook JSON or profile PII (`full_name`, `headline`, `email`, `picture_url`, `profile_url`). Unrelated profiles leave zero rows in PostgreSQL.
7. **Deduplication:** Exact webhook retries (`evt:<id>` or body SHA-256 fallback) and repeated events for already-accepted invitations are deduplicated in `linkedin_relation_events` (`UNIQUE (workspace_id, dedup_key)` and unique partial index on `(workspace_id, provider_event_id)`).
8. **Safe HTTP responses:** Webhook responses return only `{"ok": true, "outcome": "processed" | "duplicate" | "unmatched" | "ignored"}` or sanitized errors without internal IDs.

---

## Suppression, Opt-Outs, and Timeline Tracking

- Harksome checks all three workspace suppression/opt-out sources on every write and webhook acceptance:
  1. `contacts.suppressed = true`
  2. Active `dispatch_guards` rows with `reason = 'opt_out'` (`channel IN ('all', 'linkedin')`)
  3. Explicit opt-out rows in `subscriptions` (`subscribed = false`)
- Suppressed or opted-out contacts cannot have invitations prepared, cannot be recorded as `sent` or `accepted`, and are NOT transitioned to `accepted` when a `relation.new` webhook arrives (instead, Harksome records `outcome = 'suppressed'` for dedup, emits `linkedin.invitation_acceptance_suppressed`, keeps `status = 'sent'`, and keeps suppression/opt-outs intact). Closing an invitation via `cancelled` or `declined` remains permitted.
- `linkedin_connection_list` computes live `contact_suppressed`, `contact_opted_out`, and `messaging_blocked` flags on every read.
- Every state change writes an ordered workspace timeline event to `events` under the workspace commit fence and stores its monotonic `events.id` on `linkedin_invitations` (`prepared_event_id`, `sent_event_id`, `accepted_event_id`, `outcome_event_id`, `last_event_id`) and `linkedin_relation_events.crm_event_id`:
  - `linkedin.invitation_prepared`
  - `linkedin.invitation_sent`
  - `linkedin.invitation_accepted` (`source: "owner_recorded" | "unipile_webhook"`, with `provider_event_id` when present)
  - `linkedin.invitation_declined`
  - `linkedin.invitation_cancelled`
  - `linkedin.invitation_acceptance_suppressed`

---

## Integration Wiring Notes

Assigned scope covers `src/connections.rs`, `src/connections_test.rs`, `migrations/0014_connections.sql`, and `docs/connections.md`. To wire into shared modules:

1. **`src/crm.rs`:**
   - Declare `#[path = "connections.rs"] pub(crate) mod connections;`
   - Extend `more_tools()` with `connections::tools()`
   - Mark `"linkedin_connection_list"` as a read command (not writing) and dispatch it in `read()` to `connections::run(t, a, name, v).await`
   - Mark `"linkedin_invitation_record"` in the human-only write list (`a.human || !matches!(...)`)
   - Dispatch `"linkedin_invitation_prepare" | "linkedin_invitation_record"` in `write()` via `return connections::run(t, a, name, v).await;`
2. **`src/main.rs`:**
   - Merge `.merge(crm::connections::router(db.clone()))` into the public `app` router alongside `inbound::router` and `account_callbacks::router`.
