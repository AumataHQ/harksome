# Bounded Autonomous Campaign Grants

Autonomous campaign grants let a human workspace owner delegate tightly bounded campaign outreach authority to one named agent without requiring per-plan manual approval for in-scope contacts. Ordinary owner approval via `plan_decide` remains intact and unaffected.

Nothing is enabled by default. Autonomous grants are strictly opt-in and fail closed.

## Mandatory Runtime Gates

1. **Server flag:** `COMET_AUTONOMOUS_OUTREACH=enabled` (exact match) must be set. Any missing or non-exact value disables `grant_save`, grant-backed `plan_save` / `plan_preview`, resuming grant-approved plans, and execution-time claims in `grants::hold`. `grant_list` and `grant_revoke` stay available when the flag is off so owners can inspect and revoke grants at any time.
2. **Agent permission:** The grantee agent must be enabled and hold `send_mode = "allow"` (set separately by an owner via `agent_set`). Grants never escalate an agent's permissions; agents in `review` or `deny` cannot auto-authorize plans with a `grant_id`.
3. **Live delivery policy (`unipile` senders):** Existing live delivery rules (`COMET_UNIPILE_V2=1`, `COMET_UNIPILE_LIVE_DELIVERY=enabled`, `COMET_UNIPILE_WORKSPACE_ALLOWLIST`, verified healthy account, enabled live-authorized sender, and exact `COMET_UNIPILE_TEST_ROUTES` matching `live::allowed`) remain mandatory at `grant_save`, `plan_save`, `plan_preview`, and execution (`grants::hold`).

## Grant Scope and Frozen Snapshot

An owner creates or edits a grant through `/api/command` with `grant_save` (owner credential + `Idempotency-Key`). A grant binds:

- `agent_id`: one enabled non-human agent in the workspace (immutable after creation).
- `campaign_id`: one non-completed, non-cancelled campaign (immutable after creation).
- `audience_version`: exact current version of the campaign's audience. Creating (or re-freezing on edit) snapshots every active, unsuppressed, non-opted-out member with an address on `channel` into `campaign_grant_recipients` with their frozen `(contact_id, contact_version, recipient)`.
- `sender_id` and `channel`: one enabled sender whose channel matches `channel` (immutable after creation).
- `expires_at`: required future RFC 3339 timestamp. No touch may be scheduled or executed after `expires_at`.
- `outreach_cutoff_at`: optional future RFC 3339 timestamp (`<= expires_at`). When set, no touch may be scheduled or executed after `outreach_cutoff_at`.
- `max_new_contacts_per_day`: integer `1..=1000`, defaulting to `25`. Enforced over a rolling 24-hour window across distinct contacts newly reached under the grant. Follow-up touches to an already-contacted person do not consume a new-contact slot.
- `max_touches`: integer `1..=50`. Maximum total touches per contact plan under the grant.
- `total_budget`: integer `1..=100000`. Lifetime ceiling on total touches claimed under the grant across all contacts.

Harksome prescribes no canned sequence or fixed messaging cadence; the agent authors each contact's individual plan and touches within the grant bounds.

## Command Surface

| Command | Access | Purpose |
|---|---|---|
| `grant_save` | Owner only (`/api/command`) | Create a grant, or update mutable bounds (`expires_at`, `outreach_cutoff_at`, `max_new_contacts_per_day`, `max_touches`, `total_budget`, or re-freeze `audience_version`) by `id` and current `version`. Revoked grants cannot be edited. |
| `grant_revoke` | Owner only (`/api/command`) | Permanently revoke a grant (`id`, optional `version`, optional `reason`) and immediately invalidate all active grant-backed plan approvals under it. Works even when `COMET_AUTONOMOUS_OUTREACH` is off. |
| `grant_list` | MCP (agents) and `/api/command` (owners) | List grants with frozen recipient counts, live status, and current usage. MCP agents only see their own grants; owners see the workspace and may filter by `agent_id`, `campaign_id`, `sender_id`, and `active_only`. |

Only `grant_list` is exposed through MCP (`grants::tools()`).

## Planning, Preview, Invalidation and No Revival

- **Auto-authorization (`plan_save` with `grant_id`):** Agents supply explicit `grant_id` alongside plan content (`contact_version`, `touches`, etc.). Harksome locks the grant row, verifies `COMET_AUTONOMOUS_OUTREACH=enabled`, `send_mode = "allow"`, agent ownership, active/unexpired/pre-cutoff grant state, frozen membership (`contact_version`, `recipient`, never subsequently removed from `audience_versions`), no suppression/opt-out, no owner rejection of the plan since the grant was created, per-touch sender/channel/recipient/due-time bounds, `max_touches`, remaining `total_budget`, and `live::allowed` (for `unipile`). Any violation rejects the call with no partial write.
- **Preview (`plan_preview` with `grant_id`):** Runs the exact `plan_save` path inside a rolled-back transaction, returning `approval: "approved"`, `saved: false`, `id: null` (for new plans), and a `grant` quota summary plus warnings when the rolling 24-hour new-contact limit is currently reached.
- **No revival of stale approvals:**
  - Downgrading an agent from `allow` (to `review`, `deny`, or disabled) triggers `actors_grant_invalidation`, permanently stamping `invalidated_at` on live grant-backed decisions while leaving ordinary owner approvals (`grant_id IS NULL`) untouched. Restoring `allow` never revives those approvals.
  - Before any `grant_save` edit mutates the row, stale or expired grant approvals are permanently invalidated so extending `expires_at` or raising ceilings cannot revive them. After the edit, remaining approvals are rechecked against the new bounds and invalidated (`"grant updated"`) if out of scope.
  - Removing a contact from the audience revokes them in `campaign_grant_recipients` and invalidates their plan; re-adding the contact cannot restore eligibility under the old grant snapshot.
  - Status-only `plan_save` calls cannot accept `grant_id` and recheck grant validity on resume (`status: "active"`).
  - Revoking a grant invalidates only grant-backed approvals for that grant; ordinary owner approvals remain approved, and an owner can still manually approve any valid plan via `plan_decide`.

## Execution Enforcement (`grants::hold`)

The delivery worker calls `campaigns::grants::hold(t, workspace_id, touch_id)` inside the claim/dispatch transaction before recording an action or re-attempting dispatch:

- Ordinary owner-approved touches (`plan_decisions.grant_id IS NULL`) return `Ok(None)`.
- Grant-backed touches lock the `campaign_grants` row `FOR UPDATE`, recheck `COMET_AUTONOMOUS_OUTREACH=enabled`, revocation, approval validity, `expires_at`, `outreach_cutoff_at`, `plan.stop_at`, current agent `allow` authority, scope, frozen contact/recipient/audience invariants, suppression/opt-out, and `live::allowed` (for `unipile`).
- Quota checks and reservations (`campaign_grant_usage` and `campaign_grant_contacts`) execute atomically under the row lock. Retries of an already-reserved `touch_id` recheck all live constraints and lowered ceilings without double-counting, and transaction rollbacks automatically release uncommitted reservations.

## Audit Events

- `grant.saved` (actor: owner, detail includes `action`: `"created"` | `"updated"`, bounds, `frozen_contacts`, `invalidated_plans`)
- `grant.revoked` (actor: owner, detail includes `reason` and `invalidated_plans`)
- `plan.auto_authorized` (actor: agent, contact-scoped, detail includes `grant_id`, `grant_version`, `granted_by`)
- `plan.approval_invalidated` (emitted on revocation, edit tightening/expiry materialization, agent permission downgrade, audience removal, contact/sender/content changes)
- `plan.saved` (includes `grant_id` when auto-authorized under a grant)

## Coordinator Wiring Notes

Shared files outside this branch's scope require minimal wiring:

1. **`src/crm.rs`**:
   - Treat `"grant_list"` as a read command (not writing) and route `"grant_list"` in `read()` to `campaigns::grants::run(t, a, name, v)`.
   - Add `"grant_save" | "grant_revoke"` to the human-only allowlist in `run()` and route them in `write()` to `campaigns::grants::run(t, a, name, v)`.
   - Extend `more_tools()` with `campaigns::grants::tools()`.
2. **`src/lifecycle.rs` / `src/mcp.rs`**:
   - Add `"grant_id": uuid` to `plan` properties in `lifecycle::tools()` so MCP `plan_save` and `plan_preview` accept explicit `grant_id`.
3. **`src/delivery.rs`**:
   - In `Worker::claim()` (after `g.hold.is_none() && !g.wait`, right before `INSERT INTO actions`) and before retry re-claim in `Worker::record()` (before setting `again = true`), call `campaigns::grants::hold(&mut tx, w, touch).await?`. When `Some(reason)` is returned, record the hold via `self.hold(...)` (in `claim`) or defer/fail with `reason` (in `record`) instead of dispatching.
