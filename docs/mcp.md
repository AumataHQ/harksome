# Harksome over MCP

`tools/list` is the source of truth for input schemas. This page covers what schemas cannot say. Campaigns can send real messages using [restricted Unipile V2 delivery](unipile-v2.md). Inspect `identity.external_delivery` first. Use `sender_list` to inspect connection status. [Inbound replies](inbound.md) require a configured webhook. Check `reply_list.ingestion` before relying on provider updates.

**Compatibility:** Existing Comet service URLs, MCP server and tool names (including `mcp_servers.comet`), the `comet` package/CLI, and `COMET_*` configuration continue to work unchanged.

## Connect

Use Streamable HTTP at `/mcp` with `Authorization: Bearer <agent token>`. A bearer token identifies one agent with a home workspace. An agency owner can link it to selected clients. Use `workspace_list` and pass the intended `workspace_id` on **every** call. There is no global workspace switch. The server resolves the linked actor and its permissions on each request.

An OAuth client can start at the same endpoint on a Railway deployment with owner login configured. Discover `/.well-known/oauth-protected-resource/mcp` and `/.well-known/oauth-authorization-server`. Register at `/oauth/register` and use authorization code with S256 PKCE. Use the full HTTPS MCP URL as `resource`. Sign in to Harksome in the same browser and confirm the workspace, agent and access level. OAuth tokens stay in one workspace. Request `mcp:read` for inspection. Request `mcp:write` for changes, subject to the selected agent's permissions. Rotate refresh tokens and discard the old one. Owners can revoke connections from **Settings → Agent permissions → OAuth connections**.

Start with `capabilities` in the destination workspace. The catalog describes tools available to this connection. Its presence does not authorize execution. Inspect the agent's underlying access, subscription, explicit delegations and outreach switches. The server still checks the target record, current version, sender, audience and consent when applicable.

| HTTP status | Meaning |
|---|---|
| 401 | Token missing, unknown, or its agent is disabled |
| 403 | An owner token was used on `/mcp`, or an agent token on `/api` |
| 413 | Request body exceeded the 128 KiB (131,072-byte) `/mcp` limit |

Each POST to `/mcp` is limited to 128 KiB (131,072 bytes) for the entire JSON-RPC request body. Revoking an agent applies to its next request.

## Delegating an operation

Open the client workspace, then **Settings → Agent permissions**. Pick a workspace or linked agent, select the specific operations and set an expiration. Saving replaces the selection for that agent in this workspace. An owner can revoke all of its delegated operations without deleting the agent. Revoking an OAuth client, removing an agency link and removing a delegation are separate actions.

- `console_*` tools inspect the current workspace and handle review decisions. `tenant_*` tools cover onboarding, brand, access, agency links, domain setup and test billing. `tenant_inbox` returns this workspace only. Aggregate results across authorized clients by calling once per workspace.
- `owner_*` operations require their own explicit delegation. Write plans as the agent with `plan_save`. Delegated `owner_plan_save` changes status only. A plan author cannot approve the plan. Operations that administer other agents are sensitive. Grant them only to dedicated administrators.
- Issuing credentials, consenting to OAuth, granting these powers, elevated member invitations, transferring ownership, global opt-out reversal and platform administration remain with humans. `tenant_invite` provisions a new viewer or operator. It does not send mail.
- Workspace administration reserves each request key before acting. If the result is unknown, inspect state before starting another request. A billing redirect is returned once. Billing depends on separately configured test credentials.

## Working with CRM data

| Goal | Tools and behavior |
|---|---|
| Import and export | `contact_bulk_upsert`, `company_bulk_upsert`, `contact_export` and `company_export` use bounded batches. Check individual row outcomes before retrying. |
| Maintain data quality | Supply sourced facts with `contact_enrich`. Inspect `contact_duplicates`, preview `contact_merge`, and trace `contact_aliases`. `contact_merge_revert` preserves history. |
| Extend the data model | Use `field_list`, `field_values_get`, `field_value_set`, `field_value_clear` and `field_query`. Defining, changing or archiving fields requires delegation. |
| Understand conversations | Use `conversation_list` and `conversation_thread` to read across channels. `conversation_reply` proposes a reply through the existing messaging and plan controls. |
| Report | Use `contact_filter` and `record_filter` for compound filters. `report_query` supports structured queries and a limited English grammar. Dedicated reports cover funnel, delivery, campaigns, replies and pipeline. |
| Review imported contacts | `reachability_report` separates absent email from opt-outs. LinkedIn backfill skips ambiguous or existing addresses. Missing-email holds stay in place until explicitly reviewed. A confirmed missing-only release never makes a placeholder deliverable. |

## Reading reports

For a breakdown of deals by stage, pass these arguments to `report_query` in the selected workspace.

```json
{
  "dataset": "deals",
  "group_by": ["stage"],
  "measures": [
    {"op": "count", "alias": "deal_count"},
    {"op": "sum", "field": "value", "alias": "total_value"}
  ]
}
```

Delivery and reply metrics exclude simulations by default. Use `include_simulated: true` for rehearsals. An accepted message may still be awaiting confirmation. A pending plan is not evidence of delivery.

A reply counts toward a campaign when its related action links to that campaign. A reply without that connection can appear in workspace totals even if no campaign gets credit. Date-bounded reports exclude cumulative Twenty record counters that lack event dates. Use `include_twenty_history: false` to exclude imported history from reports that support it.

## Resume after a disconnect

Use `event_subscription_create` for a durable filtered stream. Omit `after` for new events or supply a known workspace cursor. Pull with `event_subscription_pull` and optional `wait_ms` up to 30000. Persist the results before calling `event_subscription_ack` with the returned cursor. Deduplicate by workspace and event ID. An unacknowledged event may appear again. Use `event_subscription_list` to recover the subscription and `event_subscription_unsubscribe` when finished. An external runner must poll. Harksome never launches a model.

## Outreach

1. `sender_list` and `contact_reachability` show what can be used.
2. `audience_save`, then `campaign_save`.
3. `plan_preview`, then `plan_save` with the same arguments plus `request_id`.
4. Review mode requires approval of the exact version by an owner or a separately delegated reviewer. A standing outreach grant can authorize eligible plans only when the server permits it.
5. Harksome sends each touch when it is due. You can disconnect.
6. `events_since`, `reply_list`, `delivery_history` and `delivery_issues` show what happened.

- **Preview.** It runs the real save and rolls it back, so it needs write access and refuses what a save would refuse. Each touch adds `local_time` and `warnings`. Warnings do not block a save. `saved` is false and new ids are null.
- **Schedule.** `due_at` is RFC 3339. The window is HH:MM in the plan's `time_zone`. The start is included and the end is not.
- **Revise.** Send `id`, `version` and the changed fields. `touches` replaces every undelivered touch. Content changes need new approval. To restart a stopped plan, include `"status":"active"` with the revised content so the owner can review it.
- **Pause, resume, cancel.** Send `id`, `version` and `status` (`paused`, `active` or `cancelled`) to `plan_save` or `campaign_save`. Approval survives a pause. Cancelling is final.
- **Owner pause.** `owner_hold: true` means an owner paused it. Agents can cancel it but cannot return it to `active` or `draft`. An agent with messaging permission (`send_mode` other than `deny`) can activate a campaign or resume a pause set only by agents.
- **Size limits.** A plan holds up to 50 touches (1–50 on create). Each touch allows up to 300 UTF-8 bytes for `subject` (required for `email`, no newlines) and 1–10,000 UTF-8 bytes for `body`. Because `plan_save` and `plan_preview` send every undelivered touch in one `/mcp` call, the full JSON-RPC request body must still fit within the 128 KiB (131,072-byte) `/mcp` request limit: a 50-touch plan cannot use 10,000-byte bodies on every touch (which exceeds 500 KB and returns HTTP 413). Keep combined touches plus JSON framing under 128 KiB by using fewer touches or shorter bodies.
- **Sender availability.** `simulation_only`, `disabled` or `live`. Only authorized recipient and sender combinations can use live transport. Standalone messages and editions are simulations.
- **Replies.** `ingestion: "not_connected"` means the only replies are those an owner typed in for testing. Each has a `source`.

## Delivery

`delivery_history` gives the status of each message. `accepted` indicates submission to Unipile and `delivered` indicates confirmation. `simulated_accepted` means the provider took it. `simulated` means delivery is confirmed. In `plan_list`, `delivered` counts confirmed messages only and `unconfirmed` counts the rest that were handed over. The [README](../README.md#delivery) covers timing, late messages and stop conditions.

`delivery_issues` lists what needs attention. `id` is the touch and `delivery_id` the message. `recovery` says what you and an owner can do.

| State | What you can do |
|---|---|
| `not_sent`, reason `missed` | Save the plan with new times, then ask for approval |
| `not_sent`, any other reason | Follow `recovery.agent`. The touch can still go out for four hours after it opens |
| `unknown` | `delivery_check` with the `delivery_id`. It asks the provider and never sends |
| `failed` | Ask an owner |

`checking: true` means Harksome is already asking the provider. Only an owner can retry, skip or confirm a message, with `delivery_resolve` in the console. Do not save a copy of an unknown message as a new touch or plan. It may have arrived.

## Pages

`limit` is 1 to 100 and defaults to 25. Out-of-range values are clamped. Stop when a page comes back empty.

| Tools | Send back |
|---|---|
| contact_search, record_search, sender_list, audience_list, campaign_list, plan_list, agent_list, delivery_issues | `after_id` |
| goal_list, delivery_history | `before_id` |
| events_since, reply_list | `cursor` as `after` |
| subscription_list | `after` |
| outreach_history | `before` |

Event ids only grow and become visible in order within a workspace. Numbers can be skipped, for example by a preview or another workspace, so a gap is not a missed event. Store `cursor` after handling a page. After a disconnect, continue from the stored value to miss nothing. Pass `after` on `events_since` and `reply_list` as a non-negative integer; string or negative cursors are rejected. `goal_list` and `delivery_history` show newest first, so a goal edited while you page moves to the front.

`wake_list` returns one page. `plan_get` returns the most recent decisions up to `limit`.

## Retries

Every change takes a `request_id` of 1 to 128 characters.

- After a timeout, send the same arguments with the same `request_id`. You get the original result and nothing happens twice, even when the calls overlap.
- Use a new `request_id` for a new intent. Reusing one with different arguments is refused.
- Keys belong to one identity. Two agents sending the same key make two requests.
- A refused call stores nothing, so its key can be used again.
- A replay returns the result as first stored. Read the record for its current state.

## Errors

A refused tool call returns `isError: true` and `{"error": "..."}`.

| Error | What to do |
|---|---|
| Record unavailable or version changed. Refresh and retry. | Read the record, then decide again with the new version. Missing records and other workspaces give the same answer |
| A matching record already exists. | Find and update it. A contact has one plan per campaign |
| Idempotency key belongs to a different intent | Use a new `request_id` |
| Write access denied, Messaging denied, Newsletter permission required, Human authority required | Ask an owner. Do not retry |
| An owner paused this plan (or campaign). Only an owner can resume it. | Ask an owner |
| Touch … is unknown, repeated, or already delivered or being sent. | Read the plan and send only the touches that remain |
| Only an unknown or accepted delivery can be checked. | Read `delivery_history` for its status |
| Unknown argument, Unknown tool | Read `tools/list` again |
| Database operation failed. | Check the argument types. If they are right, retry with the same `request_id` |

Other messages name the rule that was broken.

## Delegated administration

An owner can let one agent manage another agent's permissions. `delegation_set` runs on `/api/command` with the owner's credential:

```sh
curl -fsS http://127.0.0.1:4317/api/command -H "Authorization: Bearer $COMET_HUMAN" \
  -H "Idempotency-Key: $(uuidgen)" -H 'Content-Type: application/json' \
  -d '{"name":"delegation_set","arguments":{"admin_id":"…","agent_id":"…","active":true}}'
```

Send `active: false` to revoke it. `identity` lists who you administer, and `agent_list` lists who administers each agent. The delegate calls `agent_admin_set`:

- It can lower or disable the named agent, and raise it up to its own permissions.
- An owner's later `agent_set` is a ceiling until the owner raises it or grants the delegation again.
- Enabling an agent counts as granting everything that agent holds.
- It cannot change itself, an owner, or an agent it was not given. It cannot pass the grant on, and a delegate cannot be administered by another agent.
- This administrative delegation alone gives no approval rights. A separate operation grant is required.

Grants, revocations and permission changes appear in `events_since` as `agent.delegated`, `agent.delegation_revoked` and `agent.permissions`, with the actor.
