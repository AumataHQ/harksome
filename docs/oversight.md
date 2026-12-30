# Owner Outreach Oversight UI & Wiring Contract

Frontend-to-backend wiring contract for Harksome's owner outreach oversight UI in `web/app.js` and `web/app.css`, with focused browser coverage in `tests/oversight_e2e.mjs`.

## Feature Gating & Safety Posture

- **Optional `S.outreach` gating:** The oversight UI renders **only** when `GET /api/console/state` returns a non-null JSON object at `outreach`. When absent or `null`, the **Settings -> Outreach authority** tab, Inbox paused strip, and outreach cards are omitted with zero effect on existing screens or tests.
- **Paused state prominence & live-mode accuracy:** Whenever `outreach.prospects_enabled === false` or `outreach.autonomy_enabled === false`, the UI surfaces a paused strip in **Inbox** and a paused posture banner in **Settings -> Outreach authority**. While `prospects_enabled` is `false`, existing restricted Unipile V2 owner test routes (`simulation.mode === "restricted"` / live senders in `senders[]`) remain visible and controllable separately in **Settings -> Accounts & Unipile**. When `outreach.prospects_enabled === true`, restricted live test labels are suppressed across the top bar, Workspace modal, Inbox, Campaigns, External clients, and Accounts & Unipile so live prospect outreach is never mislabeled as restricted test-only.
- **Server-side validation:** All mutations use `sendCommand(name, arguments)` (`POST /api/command` with owner Bearer auth + `Idempotency-Key` UUID) followed by `refresh(false)`. Server errors surface inline in `#formError`.
- **LinkedIn never auto-sends:** LinkedIn invitations are strictly manual handoff with safe HTTPS profile links, copy-link, copy-draft, local draft editing, and explicit confirmation to mark sent or cancel.
- **No secrets / no generic JSON editors:** Only explicit allowlisted non-secret fields render in the DOM; all forms use structured inputs.

---

## Read Contract: `GET /api/console/state`

```json
{
  "outreach": {
    "prospects_enabled": false,
    "autonomy_enabled": false,
    "resend_ready": false,
    "linkedin_authorized": false,
    "campaigns": [{ "id": "uuid", "name": "Campaign", "version": 1, "audience_id": "uuid" }],
    "audiences": [{ "id": "uuid", "name": "Audience", "version": 1 }],
    "grants": [],
    "editions": [],
    "invitations": []
  }
}
```

Existing `S.agents`, `S.senders`, and `S.contacts` are read directly for agent names, email/LinkedIn sender accounts, contact profiles, and LinkedIn handles (`contact.addresses.linkedin`). `S.outreach.campaigns` (`{id, name, version, audience_id}`) and `S.outreach.audiences` (`{id, name, version}`) supply grant selectors (falling back to `S.campaigns`/`S.audiences` when omitted); selecting a campaign automatically links `audience_id` and `audience_version` from `campaign.audience_id`.

### `outreach.grants[]`

A grant binds **one** agent, campaign, its linked audience + `audience_version`, sender, and channel (`email` or `linkedin`) with explicit caps and expiry (no scopes, no `any`, no `newsletter` grant):

| Field | Type | Notes |
| --- | --- | --- |
| `id` | UUID string | Required. |
| `version` | integer \| null | Optimistic lock; forwarded on edit and `grant_revoke`. |
| `agent_id` | UUID string | Matches `S.agents[].id`. |
| `campaign_id` | UUID string | Matches `S.outreach.campaigns[].id`. |
| `audience_id` | UUID string | Linked to `campaign.audience_id` (`S.outreach.audiences[].id`). |
| `audience_version` | integer | Version of the linked audience. |
| `sender_id` | UUID string | Matches `S.senders[].id` (`email` or `linkedin`). |
| `channel` | `"email" \| "linkedin"` | Strictly `email` or `linkedin`. |
| `expires_at` | RFC 3339 string | Grant expiration timestamp. |
| `max_new_contacts_per_day` | integer | Default `25`. |
| `max_touches` | integer | Maximum touches per contact. |
| `total_budget` | integer | Total send budget across the grant. |
| `status` | string | Optional (`active`, `revoked`, `expired`, `paused`; derived from `revoked_at`/`expires_at` if omitted). |
| `used_today`, `total_used`, `granted_by`, `created_at`, `updated_at`, `revoked_at`, `revoked_by`, `revoke_reason` | optional | Disclosed in `<details>` when provided. |

### `outreach.editions[]`

Any edition `id` in `S.outreach.editions` suppresses duplicate legacy rendering from `S.editions`.

| Field | Type | Notes |
| --- | --- | --- |
| `id` | UUID string | Required. |
| `topic` | string | Newsletter topic. |
| `subject` | string | Email subject line. |
| `heading` | string | Optional editorial heading displayed above `body_text` when distinct from `subject`. |
| `preheader` | string | Optional preview text displayed under `subject`. |
| `body_text` | string | Newsletter body text. |
| `scheduled_at` | RFC 3339 or `YYYY-MM-DD` | Scheduled send date/time (date-only values format in UTC). |
| `recipient_count` | integer | **Exact** subscriber count shown unrounded in card and confirmation checkbox. |
| `status` | string | `pending_authorization`, `authorized`, `sending`, `completed`, `cancelled`. Only `pending_authorization` enters Inbox **Needs review**. |
| `content_sha256` | string | Hex content digest shown for verification and submitted with `newsletter_authorize`. |

### `outreach.invitations[]`

Rendered in **Inbox** as manual LinkedIn invitation handoffs (never auto-sent).

| Field | Type | Notes |
| --- | --- | --- |
| `id` | UUID string | Required. |
| `version` | integer | Optimistic lock; forwarded on `linkedin_invitation_record`. |
| `contact_id`, `contact_name` | UUID / string | Contact metadata (joins `S.contacts` for company and prompt context when present). |
| `sender_id` | UUID | LinkedIn sender account (joins `S.senders`). |
| `status` | string | `prepared` enters Inbox **Needs review**; recorded statuses (`sent`, `cancelled`, `accepted`, `expired`) appear in **History**. |
| `linkedin_url` | HTTPS URL or handle | Validated via `safeLinkedinUrl`: accepts only `https://linkedin.com/...`, `https://*.linkedin.com/...` (no credentials), or a bare handle matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,119}$`. Unsafe schemes (`javascript:`, `http:`, non-LinkedIn hosts) are refused. |
| `note_draft` | string | Proposed manual connection note (max 300 chars) with Copy draft + local adjust before copying. |
| `message_draft` | string | Optional follow-up message draft shown with its own Copy message button when present. |
| `reason` | string | Handoff context displayed in the right-hand Inbox panel. |
| `updated_at` | RFC 3339 string | Last update timestamp. |

---

## Write Contract: `POST /api/command`

All payload builders are centralized in `web/app.js` (`buildGrantSaveArgs`, `buildGrantRevokeArgs`, `buildNewsletterAuthorizeArgs`, `buildLinkedinInvitationRecordArgs`).

### 1. `grant_save`

- **Create** (does NOT send `audience_id`; `audience_version` is derived from the campaign's linked `campaign.audience_id`):

```json
{
  "agent_id": "<agent uuid>",
  "campaign_id": "<campaign uuid>",
  "audience_version": 3,
  "sender_id": "<sender uuid>",
  "channel": "email",
  "expires_at": "2027-02-01T18:00:00.000Z",
  "max_new_contacts_per_day": 25,
  "max_touches": 3,
  "total_budget": 100
}
```

- **Edit** (sends ONLY mutable caps, expiry, `id`, and `version`):

```json
{
  "id": "<grant uuid>",
  "version": 1,
  "expires_at": "2027-02-01T18:00:00.000Z",
  "max_new_contacts_per_day": 15,
  "max_touches": 3,
  "total_budget": 100
}
```

### 2. `grant_revoke`

```json
{
  "id": "<grant uuid>",
  "version": 1
}
```

### 3. `newsletter_authorize`

- **Authorize** (requires explicit owner confirmation checkbox):

```json
{
  "id": "<edition uuid>",
  "approve": true,
  "content_sha256": "<hex sha256>"
}
```

- **Reject** (available even when Resend is paused / `resend_ready: false`):

```json
{
  "id": "<edition uuid>",
  "approve": false,
  "content_sha256": "<hex sha256>"
}
```

### 4. `linkedin_invitation_record`

Records manual owner action on an already-prepared (`status: "prepared"`) invitation only — never auto-sends, and no manual add form exists. Marking sent requires explicit checkbox confirmation:

```json
{
  "id": "<invitation uuid>",
  "version": 1,
  "status": "sent"
}
```

Use `"status": "cancelled"` to cancel a prepared handoff.

---

## Verification

```sh
node tests/oversight_e2e.mjs
node tests/console_v2_live_test_e2e.mjs
```
