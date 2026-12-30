-- Separate Stripe test and live environments across billing tables while keeping
-- existing pre-0034 records bound to 'test' mode and preventing cross-mode mixing.

ALTER TABLE stripe_customers
    ADD COLUMN stripe_mode text NOT NULL DEFAULT 'test'
        CHECK (stripe_mode IN ('test', 'live'));

ALTER TABLE stripe_customers
    ADD CONSTRAINT stripe_customers_org_mode_customer_key
        UNIQUE (organization_id, stripe_mode, stripe_customer_id);

ALTER TABLE stripe_checkout_sessions
    ADD COLUMN stripe_mode text NOT NULL DEFAULT 'test'
        CHECK (stripe_mode IN ('test', 'live'));

DO $$
DECLARE
    v_con text;
BEGIN
    FOR v_con IN
        SELECT c.conname
        FROM pg_catalog.pg_constraint c
        WHERE c.conrelid = 'stripe_checkout_sessions'::regclass
          AND c.contype = 'c'
          AND pg_catalog.pg_get_constraintdef(c.oid) LIKE '%cs_live_%'
    LOOP
        EXECUTE pg_catalog.format(
            'ALTER TABLE stripe_checkout_sessions DROP CONSTRAINT %I',
            v_con
        );
    END LOOP;
END
$$;

ALTER TABLE stripe_checkout_sessions
    ADD CONSTRAINT stripe_checkout_sessions_id_mode_check
        CHECK (
            length(stripe_session_id) BETWEEN 5 AND 128
            AND (
                (
                    stripe_mode = 'test'
                    AND left(stripe_session_id, 3) = 'cs_'
                    AND left(stripe_session_id, 8) <> 'cs_live_'
                )
                OR (
                    stripe_mode = 'live'
                    AND left(stripe_session_id, 8) = 'cs_live_'
                    AND length(stripe_session_id) >= 9
                )
            )
        );

ALTER TABLE stripe_checkout_sessions
    ADD CONSTRAINT stripe_checkout_sessions_org_mode_customer_fkey
        FOREIGN KEY (organization_id, stripe_mode, stripe_customer_id)
        REFERENCES stripe_customers(organization_id, stripe_mode, stripe_customer_id)
        ON DELETE CASCADE;

CREATE INDEX stripe_checkout_sessions_org_mode_open
    ON stripe_checkout_sessions(organization_id, stripe_mode, expires_at DESC)
    WHERE status = 'open';

ALTER TABLE stripe_subscriptions
    ADD COLUMN stripe_mode text NOT NULL DEFAULT 'test'
        CHECK (stripe_mode IN ('test', 'live'));

ALTER TABLE stripe_subscriptions
    ADD CONSTRAINT stripe_subscriptions_org_mode_customer_fkey
        FOREIGN KEY (organization_id, stripe_mode, stripe_customer_id)
        REFERENCES stripe_customers(organization_id, stripe_mode, stripe_customer_id)
        ON DELETE CASCADE;

CREATE INDEX stripe_subscriptions_org_mode_idx
    ON stripe_subscriptions(organization_id, stripe_mode, updated_at DESC);

ALTER TABLE stripe_webhook_events
    ADD COLUMN stripe_mode text NOT NULL DEFAULT 'test'
        CHECK (stripe_mode IN ('test', 'live'));

DO $$
DECLARE
    v_con text;
BEGIN
    FOR v_con IN
        SELECT c.conname
        FROM pg_catalog.pg_constraint c
        WHERE c.conrelid = 'stripe_webhook_events'::regclass
          AND c.contype = 'c'
          AND pg_catalog.pg_get_constraintdef(c.oid) LIKE '%rejected_customer_mismatch%'
    LOOP
        EXECUTE pg_catalog.format(
            'ALTER TABLE stripe_webhook_events DROP CONSTRAINT %I',
            v_con
        );
    END LOOP;
END
$$;

ALTER TABLE stripe_webhook_events
    ADD CONSTRAINT stripe_webhook_events_outcome_check
        CHECK (outcome IN (
            'applied',
            'duplicate',
            'stale',
            'ignored_internal',
            'ignored_event',
            'ignored_unmapped_customer',
            'ignored_incomplete',
            'rejected_untrusted_price',
            'rejected_customer_mismatch',
            'rejected_mode_mismatch'
        ));

CREATE INDEX stripe_webhook_events_org_mode_idx
    ON stripe_webhook_events(organization_id, stripe_mode, event_created DESC)
    WHERE organization_id IS NOT NULL;
