-- Additive only. Durable deduplication ledger for authenticated AWS EventBridge SES
-- feedback events and workspace-scoped email suppression records for hard bounces and
-- complaints. Does not alter earlier tables or depend on migration 0012 at DDL time.

CREATE TABLE ses_events (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    dedup_key text NOT NULL CHECK (length(btrim(dedup_key)) BETWEEN 1 AND 256),
    semantic_key text CHECK (semantic_key IS NULL OR length(btrim(semantic_key)) BETWEEN 1 AND 256),
    eventbridge_id text,
    event_type text NOT NULL CHECK (length(btrim(event_type)) BETWEEN 1 AND 64),
    provider_message_id text NOT NULL CHECK (length(btrim(provider_message_id)) BETWEEN 1 AND 256),
    recipient text,
    workspace_id uuid REFERENCES workspaces,
    delivery_id uuid,
    contact_id uuid,
    outcome text NOT NULL CHECK (
        outcome IN (
            'processed',
            'unmatched',
            'ignored_sender',
            'ignored_workspace',
            'ignored_event',
            'conflict'
        )
    ),
    crm_event_id bigint,
    occurred_at timestamptz NOT NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    detail jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(detail) = 'object'),
    UNIQUE (dedup_key),
    CHECK (contact_id IS NULL OR workspace_id IS NOT NULL),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);

-- Catch replayed SES feedback delivered under a fresh EventBridge envelope id once processed.
CREATE UNIQUE INDEX ses_events_semantic_processed
    ON ses_events(semantic_key)
    WHERE semantic_key IS NOT NULL AND outcome = 'processed';

CREATE INDEX ses_events_workspace_recent
    ON ses_events(workspace_id, received_at DESC, id)
    WHERE workspace_id IS NOT NULL;

CREATE INDEX ses_events_delivery
    ON ses_events(workspace_id, delivery_id, occurred_at DESC)
    WHERE workspace_id IS NOT NULL AND delivery_id IS NOT NULL;

CREATE INDEX ses_events_provider_message
    ON ses_events(provider_message_id, occurred_at DESC);

CREATE TABLE ses_suppressions (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    email text NOT NULL CHECK (email = lower(btrim(email)) AND length(email) BETWEEN 3 AND 320),
    reason text NOT NULL CHECK (reason IN ('hard_bounce', 'complaint')),
    contact_id uuid,
    delivery_id uuid,
    provider_message_id text,
    feedback_id text,
    bounce_type text,
    bounce_subtype text,
    complaint_feedback_type text,
    occurred_at timestamptz NOT NULL,
    suppressed_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, email),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);

CREATE INDEX ses_suppressions_contact
    ON ses_suppressions(workspace_id, contact_id)
    WHERE contact_id IS NOT NULL;
