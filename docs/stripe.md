# Stripe Billing: Test/Live Separation, Lifecycle & Operator Runbook

The internal Starter identifier means One Company ($99/month). Agency is $499/month. Use the same monthly amounts in USD for sandbox prices. On Harksome public hosts, redirects return to https://app.harksome.com. Leave all credentials absent for a non-billing preview.


Harksome supports isolated Stripe **test** (sandbox) and **live** (production) subscription billing for `starter` and `agency` organization plans. **Billing is disabled by default, and live payment collection always defaults fail closed.**

- Billing never authorizes outbound email or LinkedIn delivery.
- `internal` organizations are permanently immutable to all checkout, portal, and webhook operations.
- Checkout and Billing Portal redirect returns (`/?billing=checkout_return`, `/?billing=checkout_cancel`, `/?billing=portal_return`) are UI hints only and never grant or modify access. Only signed Stripe webhooks mutate organization billing state.
- All Stripe API requests in production are pinned to `https://api.stripe.com/v1/...` with TLS-only transport, redirects disabled, automatic retries disabled, bounded reads, and explicit timeouts.

---

## 1. Plans, Limits, and Over-Limit Transitions

| Plan | Workspaces | Active Human Seats | Contacts |
| --- | ---: | ---: | ---: |
| `trial` (14 days) | 3 | 10 | 1,000 |
| `starter` | 1 | 5 | 10,000 |
| `agency` | 50 | 250 | 250,000 |
| `internal` | 500 | 5,000 | 5,000,000 |

### Over-Limit Behavior (Downgrades and Trial-to-Starter)

- **No destructive data deletion:** Downgrading from `agency` (or a multi-workspace `trial`) to `starter` never deletes existing workspaces, members, or contacts.
- **Growth is gated immediately:** While usage exceeds the effective plan's caps, creating new workspaces (`tenants::manage`), inviting or re-enabling seats (`tenant_access::manage`), and adding new contacts (`tenants::contacts_full`) are blocked by server-side limits.
- **Remediation stays open:** Administrators can still revoke excess seats while over limit, and owners can upgrade back to `agency` via the Stripe Customer Portal at any time.
- **Inactive subscriptions (`past_due`, `unpaid`, `paused`, `canceled`):** Worker claims (`comet_subscription_active`) and regular writes stop immediately. Existing records remain readable, and safety stop controls (suppress contact, unsubscribe, cancel newsletter, revoke grant, pause/cancel campaign or plan, disable/restrict agent) remain available to owners and admins.
- **Visibility:** `billing_status` reports `over_limit` (current usage vs. effective plan limits with `exceeded` and `excess` counts) and `plans.{starter,agency}` (`fits_current_usage` and `exceeded_resources`), and `checkout` echoes the target plan's `over_limit` summary alongside the checkout URL.

---

## 2. Environment Configuration and Mode Separation

Test and live Stripe environments use **completely separate environment variables** and can never coexist in the same service instance.

### Test Mode (Existing Explicit Sandbox Configuration)

All four variables below must be set together (with **no** `COMET_STRIPE_LIVE_*` credentials or prices set, `COMET_STRIPE_LIVE_BILLING` unset or `disabled`/`off`, and `COMET_STRIPE_BILLING_DISABLED` not active):

| Variable | Requirement |
| --- | --- |
| `COMET_STRIPE_TEST_KEY` | Stripe test secret key starting with `sk_test_` (rejects `sk_live_`, `rk_*`, `pk_*`). |
| `COMET_STRIPE_WEBHOOK_SECRET` | Test webhook endpoint signing secret starting with `whsec_`. |
| `COMET_STRIPE_STARTER_PRICE` | Test recurring Starter price ID starting with `price_`. |
| `COMET_STRIPE_AGENCY_PRICE` | Test recurring Agency price ID starting with `price_` (must differ from Starter). |
| `RAILWAY_PUBLIC_DOMAIN` | Bare public DNS hostname (no scheme/port/path). Required for checkout/portal return URLs; optional for test webhook-only deployments. |

### Live Mode (Fail-Closed Default, Explicit Opt-In Required)

Live mode activates **only** when **every** requirement below is met simultaneously:

| Variable | Requirement |
| --- | --- |
| `COMET_STRIPE_LIVE_BILLING` | Must be exact lowercase `enabled`. Unset, empty, `disabled`, or `off` keeps live off. Any other value (e.g., `1`, `true`, `ENABLED`) fails closed (`misconfigured`) and never falls back to test mode. |
| `COMET_STRIPE_LIVE_KEY` | Stripe live secret key starting with `sk_live_` (rejects `sk_test_`, `rk_*`, `pk_*`). |
| `COMET_STRIPE_LIVE_WEBHOOK_SECRET` | Live webhook endpoint signing secret starting with `whsec_`. |
| `COMET_STRIPE_LIVE_STARTER_PRICE` | Live recurring Starter price ID starting with `price_`. |
| `COMET_STRIPE_LIVE_AGENCY_PRICE` | Live recurring Agency price ID starting with `price_` (must differ from Starter). |
| `RAILWAY_PUBLIC_DOMAIN` | **Mandatory in live mode.** A domainless local process can never activate live Stripe billing. |
| Test variables | **Must all be unset/empty.** Setting any `COMET_STRIPE_TEST_KEY`, `COMET_STRIPE_WEBHOOK_SECRET`, `COMET_STRIPE_STARTER_PRICE`, or `COMET_STRIPE_AGENCY_PRICE` alongside live variables fails closed (`misconfigured`). |

### Hard Environment & Old-Subscription Boundaries

1. **No mixed env configuration:** Populating any test variable and any live variable in the same deployment forces `config_state: "misconfigured"`, `mode: "unconfigured"`, checkout/portal failure, and HTTP `503` on `/webhooks/stripe`.
2. **Strict `livemode` and session-prefix validation:**
   - Test mode requires `livemode: false` on every Stripe API response and webhook event, and rejects `cs_live_*` checkout session IDs.
   - Live mode requires `livemode: true` on every Stripe API response and webhook event, and requires `cs_live_*` checkout session IDs.
3. **Database-enforced mode lock (`migrations/0034_stripe_modes.sql`):**
   - `stripe_customers`, `stripe_checkout_sessions`, `stripe_subscriptions`, and `stripe_webhook_events` store `stripe_mode IN ('test', 'live')` (existing pre-0034 records default to `'test'`).
   - `stripe_customers` holds at most one customer per organization, and composite foreign keys `(organization_id, stripe_mode, stripe_customer_id)` make cross-mode links impossible at the PostgreSQL level.
   - An organization with `test` billing records cannot start `live` checkout, open the `live` portal, or accept `live` webhooks (and vice versa): `billing_status` reports `environment_mismatch: true`, `can_checkout: false`, `can_portal: false`, and cross-mode webhooks record `outcome: "rejected_mode_mismatch"`.
4. **No duplicate or untracked old subscriptions:**
   - Checkout checks local non-terminal subscriptions, blocks organizations that already hold an active/past_due paid plan (`starter` or `agency`) without a tracked subscription in the active mode (`untracked_paid_plan`), and paginates `GET /v1/subscriptions?customer=...&status=all&limit=100` (up to 5 pages, failing closed if `has_more` remains true or any item has mismatched `livemode`).
   - Only single-item (`quantity = 1`) subscriptions matching the active mode's exact configured Starter or Agency price ID can grant or change plan entitlements. Metadata plan names are ignored.

---

## 3. Live-On, Live-Off, and Emergency Kill Switches

### Global Kill Switch (Test and Live)

Set `COMET_STRIPE_BILLING_DISABLED=1` (any non-empty value other than `0` or `false` activates the kill switch) and redeploy/restart:

- `billing_status` immediately reports `mode: "unconfigured"`, `live: false`, `configured: false`, `config_state: "disabled"`, `can_checkout: false`, `can_portal: false`.
- `checkout` and `portal` fail closed immediately (`"Stripe billing is disabled"`).
- `POST /webhooks/stripe` returns `503 Service Unavailable` so Stripe retries later without dropping events.
- Existing organization plans, workspaces, customer records, and migrations remain untouched.

### Immediate Live-Off Switch

To stop live billing without removing live secrets from the secret store:

1. Set `COMET_STRIPE_LIVE_BILLING=disabled` (or unset `COMET_STRIPE_LIVE_BILLING`) and restart/redeploy.
2. Because test variables are not set on a live service, the server drops cleanly to `mode: "unconfigured"` (`config_state: "disabled"` or `"unconfigured"`) and `POST /webhooks/stripe` returns `503` — it will **never** fall back to test mode.
3. Optional belt-and-suspenders: also disable the webhook destination in the Stripe Dashboard (Live mode) and set `COMET_STRIPE_BILLING_DISABLED=1`.

### Live-On Procedure (Only After Explicit Operator Authorization)

1. Complete the **Sandbox Proof Checklist** below in Stripe test mode and verify CI (`cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`) is green on the release commit.
2. In Stripe **Live** mode, create dedicated recurring Starter and Agency prices, configure the Customer Portal (allow plan switching only between those exact Starter and Agency prices, cancellation, and payment-method updates), and register the public HTTPS webhook endpoint `https://<RAILWAY_PUBLIC_DOMAIN>/webhooks/stripe` for the events listed in Section 4.
3. Remove all `COMET_STRIPE_TEST_*` / `COMET_STRIPE_WEBHOOK_SECRET` / `COMET_STRIPE_STARTER_PRICE` / `COMET_STRIPE_AGENCY_PRICE` variables from the production service.
4. Store `COMET_STRIPE_LIVE_KEY`, `COMET_STRIPE_LIVE_WEBHOOK_SECRET`, `COMET_STRIPE_LIVE_STARTER_PRICE`, and `COMET_STRIPE_LIVE_AGENCY_PRICE` in the server secret store while leaving `COMET_STRIPE_LIVE_BILLING` unset. Redeploy and confirm `billing_status` still reports `mode: "unconfigured"` and `POST /webhooks/stripe` returns `503`.
5. Only when authorized to accept live payments, set `COMET_STRIPE_LIVE_BILLING=enabled` (and ensure `COMET_STRIPE_BILLING_DISABLED` is unset or `0`), redeploy, and verify `billing_status` reports `mode: "live"`, `live: true`, `config_state: "ready"`.
6. Never reuse a sandbox-tested organization in live mode; live subscriptions must run on clean organizations without `stripe_mode = 'test'` records.

### Rollback Notes

`migrations/0034_stripe_modes.sql` is additive on existing `test` rows (`DEFAULT 'test'`). Never drop billing tables or delete rows from `_sqlx_migrations`. Before rolling back to a pre-0034 release, turn live billing off (`COMET_STRIPE_LIVE_BILLING=disabled`, disable the live Stripe webhook endpoint) so live webhooks do not hit a test-only binary.

---

## 4. Webhook Endpoint and Event Lifecycle

Register `POST https://<RAILWAY_PUBLIC_DOMAIN>/webhooks/stripe` separately in Stripe Test mode and Stripe Live mode, storing each endpoint's `whsec_...` secret in its matching env var.

### Subscribed Stripe Events

| Event | Server Behavior |
| --- | --- |
| `checkout.session.completed` | Marks tracked open checkout session `complete`. **Never grants access directly.** |
| `checkout.session.expired` | Marks tracked open checkout session `expired`. |
| `checkout.session.async_payment_succeeded` | Marks tracked open checkout session `complete`. **Never grants access directly.** |
| `checkout.session.async_payment_failed` | Marks tracked open checkout session `expired` so the owner can retry checkout. |
| `customer.subscription.created` | Validates customer, mode, org metadata, and trusted single-item price. `incomplete` is stored without granting access (`ignored_incomplete`). `active`/`trialing` grants access and closes open checkout sessions. |
| `customer.subscription.updated` | Reconciles upgrades (`starter` ↔ `agency`), `cancel_at_period_end` toggles (scheduled cancel / before-period-end reactivation), `past_due`, `unpaid`, `paused`, `active`, `canceled`, and `current_period_end`. |
| `customer.subscription.deleted` | If `status == "incomplete_expired"`, marks terminal without overwriting an active `trial` (`ignored_incomplete`). Otherwise marks terminal `canceled` (even if the price was retired) and sets `organizations.status = 'canceled'`. |
| `customer.subscription.paused` | Marks subscription `paused` and sets `organizations.status = 'past_due'`. |
| `customer.subscription.resumed` | Requires trusted price; restores `organizations.status = 'active'` (or `'trialing'`). |
| `invoice.payment_failed` | Ignores `subscription_create`; transitions newer tracked `active`/`trialing` subscriptions to `past_due`. Supports both `invoice.subscription` and `invoice.parent.subscription_details.subscription`. |
| `invoice.payment_action_required` | Ignores `subscription_create`; transitions newer tracked `active`/`trialing` subscriptions to `past_due` until authentication succeeds. |
| `invoice.paid` / `invoice.payment_succeeded` | Ignores `subscription_create` and already-active renewals; recovers a newer tracked `past_due`/`unpaid` subscription back to `active` only if its stored price is still trusted and not terminal. |

### Signature, Replay, and Idempotency Rules

- Signatures are verified with constant-time HMAC-SHA256 on `<t>.<raw_body>` before JSON parsing (`±300s` replay window, multiple `v1=` values supported for zero-downtime secret rotation). Invalid or missing signatures return `401 Unauthorized`.
- Payloads over `524,288` bytes return `413 Payload Too Large`. Malformed envelopes or mismatched `livemode` / session ID prefix return `400 Bad Request`.
- Events are claimed atomically by `stripe_event_id` in `stripe_webhook_events`. Re-deliveries return `200 OK` with `outcome: "duplicate"` (or `"rejected_mode_mismatch"` if seen under the other mode). Transient DB failures roll back the claim and return `503 Service Unavailable` so Stripe retries.
- Terminal subscriptions (`canceled`, `incomplete_expired`) and older timestamps are rejected as `outcome: "stale"` so delayed or out-of-order webhooks can never downgrade an active upgrade or resurrect a canceled subscription.

---

## 5. Sandbox Proof Checklist (Stripe Test Mode)

Execute every item below against an isolated Stripe **test** account and a non-internal fictional test organization before requesting authorization to enable live billing:

- [ ] **1. Default-off & kill switch:** With no Stripe env vars set (and again with `COMET_STRIPE_BILLING_DISABLED=1`), verify `billing_status` reports `mode: "unconfigured"`, `checkout` and `portal` fail closed, and `POST /webhooks/stripe` returns `503`.
- [ ] **2. Test-only config & mixed-env rejection:** Configure the 4 test variables plus `RAILWAY_PUBLIC_DOMAIN`. Confirm `billing_status` reports `mode: "test"`, `live: false`, `config_state: "ready"`. Temporarily verify that setting any `COMET_STRIPE_LIVE_*` variable alongside test vars (or setting `COMET_STRIPE_LIVE_BILLING=true`) fails closed to `unconfigured` / `503`.
- [ ] **3. Webhook signature & mode boundaries:** Send an unsigned or wrongly signed request to `/webhooks/stripe` -> expect `401`. Send a signed payload with `livemode: true` -> expect `400`. Rotate the webhook secret (multiple `v1=` headers) -> expect `200`.
- [ ] **4. Checkout idempotency & redirect non-grant:** Trigger Starter checkout twice concurrently -> confirm one Stripe test customer and one `cs_test_` checkout session are created and returned. Visit the return URL without completing payment -> confirm `organizations` stays `trial` / `trialing`.
- [ ] **5. Abandoned checkout preservation:** Abandon a test checkout (`incomplete` -> `incomplete_expired` or `checkout.session.expired`) -> confirm the organization's `trial` / `trialing` status is preserved and a new checkout can be started.
- [ ] **6. Starter activation & duplicate-checkout guard:** Complete Starter checkout with a Stripe test card. Wait for signed `customer.subscription.created` / `updated` -> confirm `plan = "starter"`, `status = "active"`, `can_checkout: false`, `portal_required: true`, and `checkout` is refused in favor of `portal`.
- [ ] **7. Portal upgrade & over-limit downgrade:** Open Customer Portal (`portal` action), upgrade to Agency, confirm `plan = "agency"` and `kind = "agency"`. Create >1 client workspace and >5 seats. Downgrade back to Starter in Customer Portal -> confirm existing workspaces/seats/contacts survive intact, `over_limit.any == true`, new workspace creation and new seat invites are blocked, revoking excess seats works, and upgrading back to Agency clears `over_limit` and restores growth.
- [ ] **8. Payment failure & recovery:** Trigger a renewal payment failure (`invoice.payment_failed` or `past_due` via Stripe CLI / test clock) -> confirm `status = "past_due"`, worker claims stop (`comet_subscription_active == false`), and regular writes are blocked while safety stops remain allowed. Update test payment method in Customer Portal and pay invoice (`invoice.paid` / `active`) -> confirm `status = "active"` and full access resumes.
- [ ] **9. Cancellation & reactivation:** Schedule cancel at period end in Customer Portal -> confirm `status = "active"`, `cancel_at_period_end: true`. Undo cancellation in Portal -> confirm `cancel_at_period_end: false`. Cancel immediately (`customer.subscription.deleted`) -> confirm `status = "canceled"`, `can_checkout: true`, `can_portal: true`. Start a fresh Checkout for Agency -> confirm new subscription activates and old canceled subscription cannot overwrite it.
- [ ] **10. Replay, out-of-order, and security boundaries:** Re-deliver a processed event from Stripe Dashboard -> confirm `200` with `outcome: "duplicate"` and no state change. Verify untrusted price IDs (`rejected_untrusted_price`), cross-org metadata spoofing (`rejected_customer_mismatch`), and `internal` org webhooks (`ignored_internal`) produce zero unauthorized mutations.
- [ ] **11. Clean live boundary dry-run (no charges):** Remove test variables, stage live variables with `COMET_STRIPE_LIVE_BILLING=disabled` -> confirm `mode: "unconfigured"` and `/webhooks/stripe` returns `503`. Confirm a sandbox-tested organization cannot use live mode (`environment_mismatch: true`).

---

## 6. Web UI & API Contract

The organization owner receives the `billing` object inside `tenants::context` (`billing_status` action) and invokes `checkout` / `portal` through `POST /api/tenants` (or mandated MCP `tenant_context`, `tenant_checkout`, `tenant_portal`).

### `billing_status` Response (`context.billing`)

```json
{
  "mode": "unconfigured | test | live",
  "live": false,
  "configured": true,
  "config_state": "ready | disabled | unconfigured | missing_domain | misconfigured",
  "customer": true,
  "customer_mode": "test | live | null",
  "environment_mismatch": false,
  "plan": "trial | starter | agency | internal",
  "status": "trialing | active | past_due | canceled",
  "trial_ends_at": "2027-01-12T00:00:00Z",
  "subscription_status": "incomplete | trialing | active | past_due | unpaid | paused | canceled | null",
  "cancel_at_period_end": false,
  "current_period_end": "2027-01-29T00:00:00Z",
  "has_active_subscription": true,
  "can_checkout": false,
  "can_portal": true,
  "portal_required": true,
  "checkout_blocked_reason": "existing_subscription",
  "over_limit": {
    "any": false,
    "workspaces": { "used": 1, "limit": 1, "exceeded": false, "excess": 0 },
    "seats": { "used": 2, "limit": 5, "exceeded": false, "excess": 0 },
    "contacts": { "used": 42, "limit": 10000, "exceeded": false, "excess": 0 }
  },
  "plans": {
    "starter": {
      "limits": { "workspaces": 1, "seats": 5, "contacts": 10000 },
      "fits_current_usage": true,
      "exceeded_resources": []
    },
    "agency": {
      "limits": { "workspaces": 50, "seats": 250, "contacts": 250000 },
      "fits_current_usage": true,
      "exceeded_resources": []
    }
  }
}
```

### `checkout` Action (`POST /api/tenants` with `{"action": "checkout", "plan": "starter" | "agency"}`)

```json
{
  "url": "https://checkout.stripe.com/c/pay/cs_...",
  "mode": "test | live",
  "plan": "starter | agency",
  "over_limit": {
    "any": false,
    "workspaces": { "used": 1, "limit": 1, "exceeded": false, "excess": 0 },
    "seats": { "used": 2, "limit": 5, "exceeded": false, "excess": 0 },
    "contacts": { "used": 42, "limit": 10000, "exceeded": false, "excess": 0 }
  }
}
```

### `portal` Action (`POST /api/tenants` with `{"action": "portal"}`)

```json
{
  "url": "https://billing.stripe.com/p/session/...",
  "mode": "test | live"
}
```

### Web UI Integration Notes

- Replace `billing.mode === 'test'` checks with `billing.mode === 'test' || billing.mode === 'live'` (or `billing.configured === true`), and clearly badge **Test mode** (`billing.mode === 'test'`) vs **Live billing** (`billing.mode === 'live'`) vs **Unconfigured / Disabled** (`billing.mode === 'unconfigured'`, using `billing.config_state`).
- Gate Checkout buttons on `billing.can_checkout` (show a helpful banner for `billing.checkout_blocked_reason`: `"existing_subscription"` -> direct owner to Customer Portal when `billing.portal_required === true`, `"environment_mismatch"` -> warn that this organization is bound to `billing.customer_mode`, `"untracked_paid_plan"` -> ask operator to reconcile, `"internal_organization"` -> internal plan).
- Gate the Customer Portal button on `billing.can_portal`.
- Surface `billing.over_limit.any` warnings (and `billing.plans[plan].exceeded_resources` before starting Starter checkout) so owners understand which caps are exceeded without implying data deletion.
- Surface `billing.subscription_status`, `billing.cancel_at_period_end`, and `billing.current_period_end` so owners see pending cancellation, payment failure (`past_due` / `unpaid`), pause (`paused`), or pending checkout (`incomplete`) states clearly.
