# LinkedIn Messaging (Unipile V2)

Harksome supports human-approved LinkedIn replies, 1:1 direct messages (DMs), and explicitly authorized LinkedIn InMail over Unipile API v2. Prospect outreach remains **off by default**, no hosted model is required, and Harksome does not automate prohibited bulk or unapproved LinkedIn activity.

## Safety & Authorization Model

Live LinkedIn delivery is fail-closed and requires **all** of the following server settings and database approvals before any outbound request is sent:

| Gate | Requirement | Notes |
| --- | --- | --- |
| Unipile V2 mode | `COMET_UNIPILE_V2=1` | Production traffic is pinned to `https://api.unipile.com` with redirects disabled. |
| Live delivery switch | `COMET_UNIPILE_LIVE_DELIVERY=enabled` | Exact lowercase `"enabled"` only. |
| Exact route allowlist | `COMET_UNIPILE_TEST_ROUTES` | Valid non-empty JSON array of exact `{workspace_id, sender_id, channel, recipient}` routes (unchanged `live::allowed` contract; no wildcards or secrets). |
| Scoped workspace credential | `COMET_UNIPILE_WORKSPACE_ALLOWLIST` | Sender's `env:UNIPILE_<ALIAS>` must be allowlisted for the workspace. |
| LinkedIn final dispatch gate | `COMET_LINKEDIN_AUTHORIZED=enabled` | Required at worker hold evaluation, final production dispatch, and `LiveDeliveryGate::AuthorizedLive` adapter delivery. Turning this off blocks LinkedIn sends without affecting authorized email senders. |
| Human approval | Enabled `actors.human = true` decision | Every live LinkedIn message must reference a claimed `plan_touches` action whose plan is currently `approved`, whose latest `plan_decisions` row was approved by an enabled human actor (`invalidated_at IS NULL`), and whose recipient/subject/body match the approved touch. Ad-hoc or agent-approved LinkedIn sends are refused. |
| Explicit InMail approval | `COMET_LINKEDIN_INMAIL=enabled` | Required in addition to all gates above before any V2/live InMail preflight or send. |

## How the Worker Determines Message Type

In `src/unipile_dispatch.rs`, the approved touch's existing `subject` field selects only the **requested** LinkedIn message type:

- **Empty or whitespace-only `subject`** -> `OutboundPayload::LinkedinMessage` (existing conversation reply if a peer-validated thread is known; otherwise a 1:1 DM).
- **Non-empty `subject`** -> `OutboundPayload::LinkedinInmail` (explicit InMail request).

A non-empty subject **never** auto-spends InMail credits or infers server authorization. If `COMET_LINKEDIN_INMAIL=enabled` is not explicitly set on the server:

- `evaluate_live_hold` holds the touch with `"linkedin inmail not authorized"`.
- Final dispatch (`UnipileDispatchProvider::send`) and `UnipileOutboundAdapter::deliver` refuse it before checking credits or calling Unipile.

## V2 Existing Conversation Replies & Peer Validation

For V2 `LinkedinMessage` sends (`subject` empty):

1. **Known thread preference**: When no explicit `existing_chat_id` is supplied, Harksome queries PostgreSQL for up to 5 recent known threads for the exact same `(workspace_id, contact_id, sender_id, provider_account_id)` across:
   - `inbound_threads` (`channel = 'linkedin'`, `provider = 'unipile'`, newest `last_message_at` first), and
   - prior `sent` `unipile_deliveries` joined to `actions` for the same `contact_id`.
   Threads belonging to other workspaces, contacts, senders, or provider accounts are never reused.
2. **Peer validation before reply**: Before posting to `POST /v2/{account_id}/chats/{chat_id}/messages/send`, Harksome resolves the intended recipient peer and calls `GET /v2/{account_id}/chats/{chat_id}` (`Cache-Control: no-cache`) to verify:
   - The returned chat ID matches the requested `chat_id`.
   - The chat is a 1:1 conversation (`is_1to1`, not group/channel, at most one peer attendee).
   - The chat is writable (not `read_only` or `disabled`).
   - The chat's peer ID matches the intended recipient (`provider_id`, resolved `sales_profile_id`, or cross-product `ACo`/`ACw` match with matching `public_identifier`).
3. **Failure and fallback rules**:
   - **Peer mismatch**: Fails closed with `v2/chat_peer_mismatch` (zero outbound `POST`s). Both explicit `existing_chat_id` and known DB threads refuse to send when the observed 1:1 peer disagrees with the recipient.
   - **Group / channel / read-only explicit chat**: Fails closed (`v2/chat_not_1to1` or `v2/chat_read_only`, zero outbound `POST`s).
   - **Deleted known thread (`404`)**: Skipped so Harksome can check an older known thread or fall back to starting a fresh 1:1 DM via `POST /v2/{account_id}/inboxes/CLASSIC_PRIMARY/chats/send` (`inmail: false`).
   - **Uncertain reply outcome (`5xx` / timeout)**: Persists `provider_chat_id` on `unipile_deliveries` so reconciliation checks `GET /v2/{account_id}/chats/{chat_id}/messages` without blind resends, even after a process restart.

## V2 InMail Credit Preflight & API Selection

For V2 `LinkedinInmail` sends (after `COMET_LINKEDIN_INMAIL=enabled`, human approval, exact route, and account `inmail_supported = true` all pass):

1. **Recruiter refusal**: Unipile V2 LinkedIn Recruiter start-chat requires `specifics.linkedin.recruiter.signature`, which Harksome does not carry; requests explicitly asking for `recruiter` fail closed (`v2/linkedin_recruiter_signature_required`) with zero HTTP calls.
2. **Live credit preflight**: Harksome calls `GET /v2/{account_id}/linkedin/inmail-credits` with `Cache-Control: no-cache` before sending. Transient or throttled preflight errors return `TransientFailure` / `Throttled` with zero outbound `POST`s.
3. **Sales Navigator before Classic**:
   - When no explicit `linkedin_api` flavor is specified (the worker path):
     - If `credits.sales_navigator > 0`, Harksome selects **Sales Navigator** (`POST /v2/{account_id}/inboxes/SALES_NAVIGATOR_PRIMARY/chats/send` with `specifics.linkedin.sales_navigator.subject`, using the recipient's `sales_profile_id` when available).
     - Else if `credits.classic > 0` and the recipient is not a Sales-Navigator-only `ACw...` ID, Harksome selects **Classic** (`POST /v2/{account_id}/inboxes/CLASSIC_PRIMARY/chats/send` with `specifics.linkedin.classic.inmail = true` and `name = subject`).
     - Else Harksome refuses with `402 linkedin/insufficient_inmail_credits` and zero outbound `POST`s.
   - When a caller explicitly requests `SalesNavigator` or `Classic`, Harksome verifies credits for that exact tier and never silently downgrades or switches tiers.

## Owner Credit Inspection Helper

`src/unipile.rs` exposes the workspace-scoped owner helper:

```rust
pub(crate) async fn linkedin_credits(db: &PgPool, w: Uuid, sender_id: Uuid) -> Result<Value>
```

It requires `COMET_UNIPILE_V2=1`, a `provider = 'unipile'` `channel = 'linkedin'` sender in workspace `w`, an allowlisted `env:UNIPILE_<ALIAS>` credential, and an active healthy (`status = 'ok'`) identity-verified `unipile_accounts` binding. It returns limited sanitized JSON without API keys, environment variable names, or raw `provider_account_id`:

```json
{
  "sender_id": "22222222-2222-4222-8222-222222222222",
  "channel": "linkedin",
  "inmail_supported": true,
  "inmail_authorized": false,
  "credits": {
    "sales_navigator": 12,
    "classic": 5,
    "recruiter": null
  },
  "preferred_api": "sales_navigator",
  "can_send_inmail": false
}
```

## Disabling or Rolling Back

- To halt all LinkedIn sends immediately while leaving authorized email unaffected, unset `COMET_LINKEDIN_AUTHORIZED` (or set it to any value other than `"enabled"`) and restart Harksome.
- To halt InMail sends while keeping LinkedIn replies/DMs enabled, unset `COMET_LINKEDIN_INMAIL` and restart Harksome.
- Reconcile any `uncertain` `unipile_deliveries` rows before retrying; never force a blind resend.
