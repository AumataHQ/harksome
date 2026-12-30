# Resend newsletters

Harksome owns topic subscriptions, the audience snapshot, per-recipient rendering, scheduling, approval and delivery history. It submits one message per consenting recipient to the [Resend Email API](https://resend.com/docs/api-reference/emails/send-email). A campaign in the Resend dashboard is unnecessary. Unipile continues to handle individual conversations.

## Configure the service

Use one Harksome workspace and a verified sending domain. Create a dedicated [sending key](https://resend.com/docs/api-reference/api-keys/create-api-key) restricted to that domain. Keep the key and signing secret in the service secret store. Agents and browsers do not need them.

| Service variable | Value |
| --- | --- |
| `COMET_RESEND_API_KEY` | Domain-scoped sending key |
| `COMET_RESEND_FROM` | Bare email address on the verified domain |
| `COMET_PUBLIC_URL` | Public HTTPS origin for Harksome |
| `COMET_NEWSLETTER_WORKSPACE` | Exact workspace UUID |
| `COMET_NEWSLETTER_TEST_RECIPIENT` | Single operator-controlled mailbox (sole allowed recipient unless `COMET_NEWSLETTER_BROADCASTS=enabled`) |
| `COMET_RESEND_WEBHOOK_SECRET` | Signing secret for this endpoint, starting with `whsec_` |
| `COMET_RESEND_DELIVERY` | Only the literal `enabled` permits authorization and dispatch |
| `COMET_NEWSLETTER_BROADCASTS` | Optional; only the literal `enabled` permits non-test subscriber sends (default off, separate from `COMET_PROSPECT_OUTREACH`) |

Register `POST /webhooks/resend` on the public origin for [email events](https://resend.com/docs/webhooks/event-types). Subscribe to `email.delivered`, `email.delivery_delayed`, `email.bounced`, `email.complained`, `email.opened`, `email.clicked`, `email.failed` and `email.suppressed`. Keep the request body unchanged for [signature verification](https://resend.com/docs/webhooks/verify-webhooks-requests). Replays use the same Svix ID. Keep this endpoint and unsubscribe routes available while sending is paused.

Non-test subscriber sends are gated exclusively by `COMET_NEWSLETTER_BROADCASTS=enabled` at both owner authorization and dispatch. Leave `COMET_NEWSLETTER_BROADCASTS`, `COMET_PROSPECT_OUTREACH` and `COMET_AUTONOMOUS_OUTREACH` off for owner-only verification. Even when `COMET_PROSPECT_OUTREACH=enabled` is set for Unipile campaigns, Resend remains limited to `COMET_NEWSLETTER_TEST_RECIPIENT` until `COMET_NEWSLETTER_BROADCASTS=enabled` is explicitly enabled, and enabling it later never retroactively sends an edition authorized in test-recipient-only mode. Restart the service after changing settings. Verify `outreach_status` reports `newsletter_provider` as `resend`, `resend_ready` as true for the configured workspace, `newsletter_broadcasts_enabled` as false for test-only mode, and both prospect and autonomous switches as false. Readiness checks local configuration. Only a delivery and signed feedback confirm the provider connection.

## Verify an owner-only delivery

1. Use a dedicated topic with one authorized owner address. Confirm consent and `newsletter_audience` before scheduling. Set `max_recipients` to 1.
2. An agent with publishing permission or the owner calls `newsletter_schedule`. Check the [edition and recipient snapshot](broadcasts.md) in `newsletter_report`. The owner alone can approve the content hash. The older `newsletter_publish` tool only simulates a newsletter.
3. Check that the report moves from queued to accepted and then delivered. Provider acceptance alone does not establish receipt by the destination mail server. Each message carries the delivery UUID in its `comet_delivery_id` tag and a stable [idempotency key](https://resend.com/docs/dashboard/emails/idempotency-keys). Reconcile unknown outcomes against the provider before taking any action.
4. Verify the unsubscribe link on the test edition. A GET displays confirmation. The signed-in owner can also remove the test subscription. Confirm there are no eligible recipients left on the test topic.

Resend uses [HTTP 429](https://resend.com/docs/api-reference/rate-limit) for both short rate limits and exhausted quotas. Short limits trigger backoff. Daily and monthly quotas return unsent recipients to owner review. Reauthorize the same edition once capacity is available to avoid repeating previous deliveries.

To stop non-test newsletter sends while keeping test-recipient verification available, unset `COMET_NEWSLETTER_BROADCASTS` and restart. To pause all Resend authorization and dispatch, disable `COMET_RESEND_DELIVERY` and restart. This also disables owner email sign-in and browser sessions while Resend is off. Owner tokens continue to work. Cancel pending editions that should never run. Leave feedback credentials in place to reconcile previous sends. No AWS resources or SES credentials are required. The historical database names `ses_events`, `eventbridge_id`, `ses_suppressions` and `broadcast_editions.prospect_outreach_authorized` remain in use to preserve event deduplication, opt-outs, suppression history and edition authorization state across upgrades.
