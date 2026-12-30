-- Additive only. Stores authenticated inbound webhook deduplication, thread associations,
-- and atomic dispatch guard state without altering earlier tables.
-- Does not reference unipile_accounts at DDL time because migration 0007 ships separately.

CREATE TABLE inbound_threads (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    channel text NOT NULL CHECK (channel IN ('email', 'linkedin', 'whatsapp', 'sms')),
    sender_id uuid NOT NULL,
    contact_id uuid,
    provider text NOT NULL DEFAULT 'unipile' CHECK (provider IN ('unipile')),
    provider_account_id text NOT NULL,
    provider_thread_id text NOT NULL,
    subject text NOT NULL DEFAULT '',
    last_message_at timestamptz NOT NULL,
    last_event_id bigint,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, id),
    UNIQUE (workspace_id, sender_id, provider, provider_account_id, channel, provider_thread_id),
    FOREIGN KEY (workspace_id, sender_id, channel) REFERENCES sender_accounts(workspace_id, id, channel),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);
CREATE INDEX inbound_threads_contact ON inbound_threads(workspace_id, contact_id, last_message_at DESC)
    WHERE contact_id IS NOT NULL;
CREATE INDEX inbound_threads_recent ON inbound_threads(workspace_id, last_message_at DESC, id);

-- Deduplication ledger for every authenticated inbound webhook delivery, including unmatched
-- accounts/contacts and ignored outbound echoes.
-- workspace_id is nullable only when provider_account_id cannot be mapped to a workspace;
-- payload-supplied workspace fields are never trusted.
CREATE TABLE inbound_events (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    provider text NOT NULL DEFAULT 'unipile' CHECK (provider IN ('unipile')),
    dedup_key text NOT NULL,
    provider_event_id text,
    provider_account_id text NOT NULL,
    channel text CHECK (channel IS NULL OR channel IN ('email', 'linkedin', 'whatsapp', 'sms')),
    event_kind text NOT NULL CHECK (event_kind IN ('reply', 'opt_out', 'bounce', 'ignored')),
    provider_message_id text,
    provider_thread_id text,
    workspace_id uuid REFERENCES workspaces,
    sender_id uuid,
    contact_id uuid,
    thread_id uuid,
    related_action_id uuid,
    sender_identifier text NOT NULL DEFAULT '',
    subject text NOT NULL DEFAULT '',
    body text NOT NULL DEFAULT '',
    occurred_at timestamptz NOT NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    out_of_order boolean NOT NULL DEFAULT false,
    opt_out boolean NOT NULL DEFAULT false,
    opt_out_reason text,
    association_status text NOT NULL CHECK (
        association_status IN (
            'matched',
            'unmatched_account',
            'unmatched_channel',
            'unmatched_contact',
            'ambiguous_contact',
            'unknown_direction',
            'ignored_outbound',
            'ignored_event'
        )
    ),
    crm_event_id bigint,
    raw_payload jsonb NOT NULL CHECK (jsonb_typeof(raw_payload) = 'object'),
    UNIQUE (provider, dedup_key),
    UNIQUE (workspace_id, id),
    CHECK ((workspace_id IS NULL) = (sender_id IS NULL)),
    CHECK (contact_id IS NULL OR workspace_id IS NOT NULL),
    CHECK (thread_id IS NULL OR workspace_id IS NOT NULL),
    CHECK (related_action_id IS NULL OR workspace_id IS NOT NULL),
    CHECK (opt_out OR opt_out_reason IS NULL),
    FOREIGN KEY (workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, thread_id) REFERENCES inbound_threads(workspace_id, id)
);
-- Message-level deduplication applies once a delivery has been matched/processed, so
-- unmatched events can be reprocessed once after account or contact mappings are added.
CREATE UNIQUE INDEX inbound_events_message_dedup
    ON inbound_events(
        workspace_id,
        sender_id,
        provider,
        provider_account_id,
        channel,
        (CASE WHEN event_kind = 'bounce' THEN 'bounce' ELSE 'message' END),
        provider_message_id
    )
    WHERE association_status = 'matched'
      AND workspace_id IS NOT NULL
      AND sender_id IS NOT NULL
      AND provider_message_id IS NOT NULL
      AND channel IS NOT NULL
      AND event_kind <> 'ignored';
CREATE INDEX inbound_events_workspace_recent
    ON inbound_events(workspace_id, received_at DESC, id)
    WHERE workspace_id IS NOT NULL;
CREATE INDEX inbound_events_contact_timeline
    ON inbound_events(workspace_id, contact_id, occurred_at DESC, id)
    WHERE contact_id IS NOT NULL;
CREATE INDEX inbound_events_thread_timeline
    ON inbound_events(workspace_id, thread_id, occurred_at ASC, received_at ASC, id)
    WHERE thread_id IS NOT NULL;
CREATE INDEX inbound_events_unmatched
    ON inbound_events(received_at DESC, id)
    WHERE association_status IN ('unmatched_account', 'unmatched_channel', 'unmatched_contact', 'ambiguous_contact', 'unknown_direction');

-- Atomic dispatch guard state updated in the same transaction as inbound dedup,
-- contact suppression, pending action cancellation, plan stops and workspace events.
-- Workers can inspect this directly alongside plan_details and contacts.suppressed.
CREATE TABLE dispatch_guards (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    contact_id uuid NOT NULL,
    channel text NOT NULL CHECK (channel IN ('all', 'email', 'linkedin', 'whatsapp', 'sms')),
    reason text NOT NULL CHECK (reason IN ('reply', 'opt_out', 'bounce')),
    contact_version bigint NOT NULL CHECK (contact_version > 0),
    inbound_event_id uuid NOT NULL,
    occurred_at timestamptz NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT now(),
    active boolean NOT NULL DEFAULT true,
    detail jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(detail) = 'object'),
    PRIMARY KEY (workspace_id, contact_id, channel, reason),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, inbound_event_id) REFERENCES inbound_events(workspace_id, id)
);
CREATE INDEX dispatch_guards_active
    ON dispatch_guards(workspace_id, contact_id, reason)
    WHERE active;

CREATE INDEX events_inbound_thread
    ON events(workspace_id, (detail->>'thread_id'), id)
    WHERE kind = 'message.inbound' AND detail ? 'thread_id';
