-- Additive only. Stores human-operated LinkedIn invitation drafts, manual owner status
-- records, and sanitized deduplication/timeline references for signed Unipile V2 relation.new
-- acceptances. Never stores raw webhook bodies, secrets, or unrelated profile records.

CREATE TABLE linkedin_invitations (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    contact_id uuid NOT NULL,
    contact_version bigint NOT NULL CHECK (contact_version >= 1),
    sender_id uuid NOT NULL,
    channel text NOT NULL DEFAULT 'linkedin' CHECK (channel = 'linkedin'),
    canonical_member_id text NOT NULL CHECK (
        length(canonical_member_id) BETWEEN 6 AND 128
        AND canonical_member_id ~ '^(ACo|ACw|ADo|AE)[A-Za-z0-9_-]+$'
    ),
    public_identifier text CHECK (
        public_identifier IS NULL
        OR (
            length(public_identifier) BETWEEN 1 AND 120
            AND public_identifier ~ '^[A-Za-z0-9._-]+$'
            AND public_identifier NOT LIKE '%..%'
            AND left(public_identifier, 1) <> '.'
            AND right(public_identifier, 1) <> '.'
        )
    ),
    linkedin_url text NOT NULL CHECK (
        linkedin_url ~ '^https://www\.linkedin\.com/in/[A-Za-z0-9._-]+/$'
        AND linkedin_url NOT LIKE '%..%'
    ),
    note_draft text NOT NULL DEFAULT '' CHECK (char_length(note_draft) <= 300),
    message_draft text NOT NULL DEFAULT '' CHECK (octet_length(message_draft) <= 10000),
    reason text NOT NULL DEFAULT '' CHECK (octet_length(reason) <= 500),
    owner_note text NOT NULL DEFAULT '' CHECK (octet_length(owner_note) <= 500),
    status text NOT NULL DEFAULT 'prepared' CHECK (
        status IN ('prepared', 'sent', 'accepted', 'declined', 'cancelled')
    ),
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    prepared_by_actor_id uuid NOT NULL,
    sent_by_actor_id uuid,
    last_recorded_by_actor_id uuid,
    accepted_source text CHECK (
        accepted_source IS NULL
        OR accepted_source IN ('owner_recorded', 'unipile_webhook')
    ),
    accepted_provider_event_id text CHECK (
        accepted_provider_event_id IS NULL
        OR length(btrim(accepted_provider_event_id)) BETWEEN 1 AND 256
    ),
    prepared_at timestamptz NOT NULL DEFAULT now(),
    sent_at timestamptz,
    accepted_at timestamptz,
    decided_at timestamptz,
    prepared_event_id bigint,
    sent_event_id bigint,
    accepted_event_id bigint,
    outcome_event_id bigint,
    last_event_id bigint,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, id),
    CHECK ((status = 'accepted') = (accepted_at IS NOT NULL)),
    CHECK ((status = 'accepted') = (accepted_source IS NOT NULL)),
    CHECK (status = 'accepted' OR accepted_provider_event_id IS NULL),
    CHECK (status <> 'sent' OR sent_at IS NOT NULL),
    CHECK (status NOT IN ('declined', 'cancelled') OR decided_at IS NOT NULL),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, sender_id, channel) REFERENCES sender_accounts(workspace_id, id, channel),
    FOREIGN KEY (workspace_id, prepared_by_actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, sent_by_actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, last_recorded_by_actor_id) REFERENCES actors(workspace_id, id)
);

-- At most one active (prepared, sent, or accepted) invitation per sender/contact and per
-- sender/canonical LinkedIn member id within a workspace. Declined or cancelled invitations
-- stay in history while allowing a fresh invitation later.
CREATE UNIQUE INDEX linkedin_invitations_active_contact
    ON linkedin_invitations(workspace_id, sender_id, contact_id)
    WHERE status IN ('prepared', 'sent', 'accepted');

CREATE UNIQUE INDEX linkedin_invitations_active_member
    ON linkedin_invitations(workspace_id, sender_id, canonical_member_id)
    WHERE status IN ('prepared', 'sent', 'accepted');

CREATE INDEX linkedin_invitations_contact
    ON linkedin_invitations(workspace_id, contact_id, updated_at DESC, id);

CREATE INDEX linkedin_invitations_sender_status
    ON linkedin_invitations(workspace_id, sender_id, status, id);

-- Deduplication and sanitized event ledger for signed Unipile V2 relation.new deliveries
-- that matched an existing invitation in the same workspace. Unrelated profiles are
-- discarded before any database write and cannot be inserted here.
CREATE TABLE linkedin_relation_events (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    dedup_key text NOT NULL CHECK (length(dedup_key) BETWEEN 1 AND 256),
    provider_event_id text CHECK (
        provider_event_id IS NULL
        OR length(btrim(provider_event_id)) BETWEEN 1 AND 256
    ),
    event_type text NOT NULL CHECK (event_type = 'relation.new'),
    sender_id uuid NOT NULL,
    invitation_id uuid NOT NULL,
    contact_id uuid NOT NULL,
    outcome text NOT NULL CHECK (
        outcome IN ('accepted', 'already_accepted', 'suppressed')
    ),
    occurred_at timestamptz NOT NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    crm_event_id bigint,
    PRIMARY KEY (workspace_id, id),
    UNIQUE (workspace_id, dedup_key),
    FOREIGN KEY (workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id),
    FOREIGN KEY (workspace_id, invitation_id) REFERENCES linkedin_invitations(workspace_id, id),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);

CREATE UNIQUE INDEX linkedin_relation_events_provider_event_id
    ON linkedin_relation_events(workspace_id, provider_event_id)
    WHERE provider_event_id IS NOT NULL;

CREATE INDEX linkedin_relation_events_invitation
    ON linkedin_relation_events(workspace_id, invitation_id, received_at DESC, id);
