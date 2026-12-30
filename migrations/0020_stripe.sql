-- Test-mode Stripe customer, checkout session, subscription, and webhook reconciliation state.
-- Depends on organizations created in 0019.

CREATE TABLE stripe_customers (
    organization_id uuid PRIMARY KEY REFERENCES organizations(id) ON DELETE CASCADE,
    stripe_customer_id text NOT NULL UNIQUE
        CHECK (left(stripe_customer_id, 4) = 'cus_' AND length(stripe_customer_id) BETWEEN 5 AND 128),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (organization_id, stripe_customer_id)
);

CREATE TABLE stripe_checkout_sessions (
    stripe_session_id text PRIMARY KEY
        CHECK (
            left(stripe_session_id, 3) = 'cs_'
            AND left(stripe_session_id, 8) <> 'cs_live_'
            AND length(stripe_session_id) BETWEEN 5 AND 128
        ),
    organization_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    stripe_customer_id text NOT NULL,
    plan text NOT NULL CHECK (plan IN ('starter', 'agency')),
    stripe_price_id text NOT NULL
        CHECK (left(stripe_price_id, 6) = 'price_' AND length(stripe_price_id) BETWEEN 7 AND 128),
    checkout_url text NOT NULL CHECK (left(checkout_url, 8) = 'https://'),
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'complete', 'expired')),
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (organization_id, stripe_customer_id)
        REFERENCES stripe_customers(organization_id, stripe_customer_id) ON DELETE CASCADE
);

CREATE INDEX stripe_checkout_sessions_org_open
    ON stripe_checkout_sessions(organization_id, expires_at DESC)
    WHERE status = 'open';

CREATE TABLE stripe_subscriptions (
    stripe_subscription_id text PRIMARY KEY
        CHECK (left(stripe_subscription_id, 4) = 'sub_' AND length(stripe_subscription_id) BETWEEN 5 AND 128),
    organization_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    stripe_customer_id text NOT NULL,
    stripe_price_id text NOT NULL
        CHECK (left(stripe_price_id, 6) = 'price_' AND length(stripe_price_id) BETWEEN 7 AND 128),
    plan text NOT NULL CHECK (plan IN ('starter', 'agency')),
    status text NOT NULL CHECK (status IN (
        'incomplete',
        'incomplete_expired',
        'trialing',
        'active',
        'past_due',
        'canceled',
        'unpaid',
        'paused'
    )),
    cancel_at_period_end boolean NOT NULL DEFAULT false,
    current_period_end timestamptz,
    stripe_created bigint NOT NULL DEFAULT 0 CHECK (stripe_created >= 0),
    last_event_created bigint NOT NULL DEFAULT 0 CHECK (last_event_created >= 0),
    last_event_type text NOT NULL DEFAULT '',
    last_event_id text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (organization_id, stripe_customer_id)
        REFERENCES stripe_customers(organization_id, stripe_customer_id) ON DELETE CASCADE
);

CREATE INDEX stripe_subscriptions_org_idx
    ON stripe_subscriptions(organization_id, updated_at DESC);

CREATE TABLE stripe_webhook_events (
    stripe_event_id text PRIMARY KEY
        CHECK (left(stripe_event_id, 4) = 'evt_' AND length(stripe_event_id) BETWEEN 5 AND 128),
    event_type text NOT NULL CHECK (length(event_type) BETWEEN 1 AND 128),
    event_created bigint NOT NULL CHECK (event_created > 0),
    payload_sha256 bytea NOT NULL CHECK (octet_length(payload_sha256) = 32),
    organization_id uuid REFERENCES organizations(id) ON DELETE SET NULL,
    stripe_customer_id text,
    stripe_subscription_id text,
    outcome text NOT NULL CHECK (outcome IN (
        'applied',
        'duplicate',
        'stale',
        'ignored_internal',
        'ignored_event',
        'ignored_unmapped_customer',
        'ignored_incomplete',
        'rejected_untrusted_price',
        'rejected_customer_mismatch'
    )),
    received_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX stripe_webhook_events_org_idx
    ON stripe_webhook_events(organization_id, event_created DESC)
    WHERE organization_id IS NOT NULL;
