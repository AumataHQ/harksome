# Organizations and client workspaces

An organization owns the subscription. Every workspace has separate contacts, history, campaigns, sender accounts, agent permissions and approvals. A direct organization starts with its own workspace. An agency owner can create and switch between client workspaces. The agency inbox combines only accessible workspaces. Platform telemetry does not grant access to client records.

## Enrollment and access

Configure the bootstrap mailbox, actor and workspace as described in the hosted configuration for your service. The existing workspace keeps its ID and data under the internal organization. Set `COMET_SIGNUP=enabled` for self-service trials. A visitor chooses an organization type and follows a time-limited email link. Provisioning runs after verification. Replaying the link or retrying creation with the same request ID cannot duplicate the workspace.

Invite each client from their workspace. Members sign in with their own email. Assign viewer, operator, approver or admin based on the access they need. The server checks membership on workspace selection. Only grant admin to someone trusted to manage workspace access. For a handoff, an agency owner initiates a transfer and the recipient accepts it. Recheck memberships, sender connections, grants and campaigns after transfer.

Create an agent credential inside its home workspace. Store the one-time token in the external MCP client. An agency owner can link a home agent to specific client workspaces. Call `workspace_list` and pass a returned `workspace_id` to a tool. Omission uses the home workspace. The delegated actor has separate permissions. Removing the link cuts off that assignment. Harksome hosts no model.

## Limits

| Plan | Workspaces | People | Contacts |
| --- | ---: | ---: | ---: |
| Trial, 14 days | 3 | 10 | 1,000 |
| One Company ($99/month, `starter`) | 1 | 5 | 10,000 |
| Agency ($499/month) | 50 | 250 | 250,000 |
| Internal | 500 | 5,000 | 5,000,000 |

Limits apply across the organization. The direct organization type also restricts client creation. Expiration blocks new work and dispatch claims. Existing records remain available to authorized readers. Cancellation and suppression controls remain available to administrators.

## Stripe sandbox

Use only an isolated Stripe test environment. Create recurring One Company and Agency test prices there, configure the test customer portal, and register the public HTTPS endpoint `/webhooks/stripe` for the following events.

- `checkout.session.completed` and `checkout.session.expired`
- `customer.subscription.created`, `customer.subscription.updated` and `customer.subscription.deleted`
- `invoice.payment_failed`

Set all four Railway service variables together through the secret manager. Use `COMET_STRIPE_TEST_KEY` for the test secret, `COMET_STRIPE_WEBHOOK_SECRET` for that endpoint's signing secret, and `COMET_STRIPE_STARTER_PRICE` and `COMET_STRIPE_AGENCY_PRICE` for the two distinct price IDs. Never put keys in the repo or browser. Without valid configuration the billing controls remain unavailable. Live keys and live events are rejected.

Verify from a non-internal test organization. Open Checkout, complete a sandbox subscription, wait for the signed event, and check the organization plan and usage. Open the customer portal, cancel, and check access after cancellation. Re-deliver an event and confirm it has no duplicate effect. A redirect alone cannot grant access.

## Deployment

Use a PostgreSQL migration account with permission to create the scoped role. The CRM transaction selects that role and sets a transaction-local workspace for row-level security. Provisioning, authentication, billing, background processing and cross-workspace summaries have explicit service-level queries. Keep the service database credential private.

Signup and billing never authorize delivery. Configure workspace-specific [Unipile accounts](unipile.md) and [Resend](resend.md) independently. The optional `COMET_RESEND_DOMAINS_KEY` enables DNS setup and verification. Without it Harksome stores a draft. Domain registration alone does not route newsletters. Keep delivery and outreach switches disabled during evaluation. Preserve transactional sign-in email.
