# Connecting an existing Unipile V2 scope

The default installation simulates delivery. The optional V2 integration links an existing email or LinkedIn account and can send an approved campaign touch to an explicitly authorized test recipient. It never needs a hosted model. Standalone `message_send` and `newsletter_publish` continue to simulate delivery.

## Link an account

1. In Unipile, verify account ownership and use a dedicated [scoped Account API Key](https://developer.unipile.com/v2.0/docs/api-keys) containing only the intended accounts. Do not give Harksome a service key. Do not move a shared account into a different scope.
2. Store the key in the service secret store as `UNIPILE_COMET_API_KEY` and set `UNIPILE_COMET_DSN=https://api.unipile.com`, `COMET_UNIPILE_V2=1` and `COMET_UNIPILE_WORKSPACE_ALLOWLIST={"<workspace UUID>":["env:UNIPILE_COMET"]}`. Use distinct aliases for different workspaces. Keep the live delivery switch off while connecting.
3. As an owner, save a disabled Unipile sender in Settings with its exact mailbox address or LinkedIn member ID and alias `env:UNIPILE_COMET`. Select **Import existing** or use `unipile_account_import` via the owner command API with just `sender_id` and a unique Idempotency-Key. Harksome checks the scoped list, verifies a unique identity with the provider and rechecks the sender and owner before saving. An unverified display name cannot establish ownership. V2 disconnects are local to Harksome.
4. Confirm account state through `unipile_account_sync` and agent-side `sender_list`. Linking an account by itself grants no sending authority.

## Restrict delivery and replies

Set `COMET_UNIPILE_TEST_ROUTES` to a JSON array of explicitly approved combinations. For example, using fictional identifiers only:

```json
[{"workspace_id":"11111111-1111-4111-8111-111111111111","sender_id":"22222222-2222-4222-8222-222222222222","channel":"email","recipient":"owner@example.invalid"}]
```

Configure [signed webhook endpoints](https://developer.unipile.com/v2.0/docs/configure-a-webhook) using only the intended provider account IDs. Store each destination's signing secret separately.

| Destination | Events | Server settings |
| --- | --- | --- |
| `/webhooks/unipile` | `email.new`, `email.new.bounce` for mail, `message.new` for authorized messaging accounts | `COMET_UNIPILE_WEBHOOK_SECRET`, `COMET_UNIPILE_WEBHOOK_ENABLED=1` |
| `/webhooks/unipile/account-status` | account connection status changes | `COMET_UNIPILE_ACCOUNT_STATUS_SECRET`, `COMET_UNIPILE_ACCOUNT_STATUS_ENABLED=1` |

The V2 receiver discards mail from unrelated correspondents before writing any inbound record. Replies and opt-outs from previously contacted recipients still count after outbound delivery is disabled. A bounce without an address must reference a known original email on that sender account. Test with a unique subject and a second owner-controlled mailbox. Do not register a catch-all destination. Keep webhook signatures and provider IDs out of agent prompts.

After reviewing the exact routes, set `COMET_UNIPILE_LIVE_DELIVERY=enabled`, redeploy and activate the matched sender as an owner. Use `identity` and `sender_list` to verify access. Public health reflects service configuration. Workspace readiness also depends on the sender, its account and its authorization. Agents cannot change the server allowlist. Campaign plans require an owner decision. Keep the agent in `review` to review simulated one-off messages as well. `accepted` means provider acceptance, not proof of inbox delivery. Reconcile uncertain outcomes before any retry.

## Stop or roll back

Before rolling back to a version without mailbox filtering, disable the provider webhook destinations and set `COMET_UNIPILE_WEBHOOK_ENABLED=0` and `COMET_UNIPILE_ACCOUNT_STATUS_ENABLED=0`. Verify that callbacks have stopped. Pause active campaigns and disable the sender. Disable the live switch and restart the service. Reconcile in-flight submissions using the provider record before allowing a new attempt. For a rollback to the simulation-only release, ensure no active plans use a live sender and all live senders are disabled first. Keep migration history and delivery records intact. Do not revoke a shared provider session. Rotate the scoped key in the secret store before expiration and verify both account sync and the webhook destinations.
