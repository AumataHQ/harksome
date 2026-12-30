# External outreach

A model runs on the operator's host. It can read goals and relationship history, research a contact, choose timing and copy, set a reminder, change a plan, or leave a contact alone. Harksome stores that intent and executes only authorized deliveries. It never invokes a model. The sample watcher is optional.

## Choose who decides

In Settings, choose an external client and its level of autonomy. The owner can change the level independently for each client. Selecting a level never enables a delivery provider or changes a server switch.

| Level | Authority for real outreach |
|---|---|
| Review | A human approves each plan version. |
| Campaign | The owner delegates one campaign to one agent. The agent chooses copy and timing for contacts in the approved audience. |
| Autonomous | The owner can also delegate a standing permission across campaigns using the same frozen audience. A campaign permission stays limited to its original campaign. |

Both forms of delegation require a named sender, channel, expiry, daily and total limits. Standing permissions share one budget across campaigns. Use `identity.autonomy_mode` for the selected level and `outreach_status` for the live switches. Check `grant_list` for the scope, expiry and remaining capacity. Include the intended grant ID explicitly when saving a plan. Without an applicable grant, request owner review. Disabling messaging blocks all three levels.

Live LinkedIn plans always require individual human approval and independent platform authorization. For manual sending, the agent can prepare a draft for the human to send on LinkedIn. Keep invitations manual. Never infer authorization from a connected account, a name match or InMail credits.

## What can leave the workspace

| Capability | Who decides | What must be active |
|---|---|---|
| Simulated message or edition | Agent within its permissions | `message_send` and `newsletter_publish` always simulate |
| Owner test email | Owner approves the plan | Exact test route on a verified Unipile V2 sender |
| Prospect message | Owner approves the plan or delegates a bounded campaign | Prospect switch and specific workspace, sender and channel |
| LinkedIn direct message | Human approves the exact plan version | Separate LinkedIn permission and eligible recipient |
| LinkedIn InMail | Same as a direct message | Separate InMail permission and available provider credits |
| LinkedIn invitation | Human in LinkedIn | Agent can draft and track only |
| Resend newsletter | Owner approves the immutable edition | Configured Resend workspace, subscription and authorized recipient |

Start with `identity`, `outreach_status`, `sender_list` and `grant_list`. Check the current contact version, reachability and history. Use `plan_preview` to evaluate a proposal. A preview reserves no capacity. For delegated plans supply the grant ID explicitly. A reminder identifies an opportunity for the external agent to reassess a relationship. An event or a reminder never authorizes delivery.

## Operating switches

Leave switches unset for simulation. The server reads environment changes on restart. Never share provider credentials with an MCP client.

- `COMET_UNIPILE_V2=1` and `COMET_UNIPILE_LIVE_DELIVERY=enabled` permit only the routes configured by the operator. Keep `COMET_UNIPILE_TEST_ROUTES` limited to known owner recipients.
- `COMET_PROSPECT_OUTREACH=enabled` is the independent master switch for prospect delivery. For Unipile also configure `COMET_PROSPECT_SENDERS` as a JSON array with exact `workspace_id`, `sender_id` and `channel` values. A sender grant does not authorize storing a whole inbox. Replies are matched against restricted routes and prior deliveries.
- `COMET_AUTONOMOUS_OUTREACH=enabled` allows a current owner grant to substitute for individual campaign decisions. An agent also needs write access and allow mode. Revoke the grant to stop future delegated sends. Delivery already submitted to a provider cannot be recalled.
- `COMET_LINKEDIN_AUTHORIZED=enabled` requires independent authorization for the intended use. Leave this off unless the applicable LinkedIn permissions allow it. `COMET_LINKEDIN_INMAIL=enabled` is separate. Never use an API capability or credit count as proof of permission. Invitations remain manual.
- Subscribe a single linked account to `message.new` at `/webhooks/unipile/linkedin` and `relation.new` at `/webhooks/unipile/relations`. Give each endpoint its own signature secret in `COMET_UNIPILE_LINKEDIN_SECRET` and `COMET_UNIPILE_RELATION_SECRET`. Set their corresponding `_ENABLED` values to `1` only after registration. Inbound callbacks do not enable outbound traffic.
- Resend delivery requires the [transport configuration](resend.md), a verified sender, a working event destination, the endpoint signing secret `COMET_RESEND_WEBHOOK_SECRET`, `COMET_PUBLIC_URL` and exact `COMET_NEWSLETTER_WORKSPACE`. Unless `COMET_NEWSLETTER_BROADCASTS=enabled`, only the explicit `COMET_NEWSLETTER_TEST_RECIPIENT` can receive an authorized edition. Never use that exception for a prospect. These are email newsletters. Native LinkedIn newsletters are outside this integration.

## Verify and stop

Read the status switches from MCP and the owner view. Test with owned accounts only. Check provider acknowledgement, a reply in the contact timeline, cessation of pending follow-ups, and opt-out suppression. Reconcile ambiguous outcomes before a new attempt. For a broad pause disable prospect, autonomous, LinkedIn, InMail, newsletter broadcasts and Resend delivery and restart. Remove test routes or disable Unipile live delivery as well for a complete outbound stop. Leave authenticated replies, bounces, complaints and unsubscribe processing online.
