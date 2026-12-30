-- Additive only. Real opt-in SES email newsletter broadcasts, kept strictly separate from
-- simulated editions/actions while sharing contacts, subscriptions, events, system_actors,
-- and dispatch_guards.

CREATE TABLE broadcast_editions (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id uuid NOT NULL REFERENCES workspaces,
    actor_id uuid NOT NULL,
    topic text NOT NULL,
    subject text NOT NULL,
    heading text NOT NULL DEFAULT '',
    preheader text NOT NULL DEFAULT '',
    body_text text NOT NULL,
    scheduled_at timestamptz NOT NULL,
    max_recipients integer NOT NULL CHECK (max_recipients BETWEEN 1 AND 10000),
    recipient_count integer NOT NULL CHECK (recipient_count >= 1 AND recipient_count <= max_recipients),
    snapshot_event_id bigint NOT NULL DEFAULT 0 CHECK (snapshot_event_id >= 0),
    content_sha256 text NOT NULL,
    status text NOT NULL CHECK (
        status IN (
            'pending_authorization',
            'authorized',
            'sending',
            'completed',
            'cancelled',
            'rejected'
        )
    ),
    authorized_by uuid,
    authorized_at timestamptz,
    authorized_content_sha256 text,
    prospect_outreach_authorized boolean NOT NULL DEFAULT false,
    cancelled_by uuid,
    cancelled_at timestamptz,
    cancel_reason text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, id),
    CHECK (
        status NOT IN ('authorized', 'sending', 'completed')
        OR (
            authorized_by IS NOT NULL
            AND authorized_at IS NOT NULL
            AND authorized_content_sha256 = content_sha256
        )
    ),
    CHECK (
        status <> 'cancelled'
        OR (cancelled_by IS NOT NULL AND cancelled_at IS NOT NULL)
    ),
    FOREIGN KEY (workspace_id, actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, authorized_by) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, cancelled_by) REFERENCES actors(workspace_id, id)
);

CREATE INDEX broadcast_editions_workspace_recent
    ON broadcast_editions(workspace_id, created_at DESC, id);
CREATE INDEX broadcast_editions_dispatch
    ON broadcast_editions(scheduled_at, id)
    WHERE status IN ('authorized', 'sending');

-- Per-recipient durable delivery queue and immutable recipient snapshot.
-- Shared contract with the SES webhook/unsubscribe handler via workspace_id, id, contact_id,
-- edition_id, recipient, topic, status, provider_message_id, unsub_token, opened_at, clicked_at.
CREATE TABLE broadcast_deliveries (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    contact_id uuid NOT NULL,
    edition_id uuid NOT NULL,
    contact_version bigint NOT NULL CHECK (contact_version > 0),
    subscription_updated_at timestamptz NOT NULL,
    recipient text NOT NULL,
    topic text NOT NULL,
    contact_name text NOT NULL DEFAULT '',
    contact_company text NOT NULL DEFAULT '',
    status text NOT NULL CHECK (
        status IN (
            'pending',
            'queued',
            'dispatching',
            'accepted',
            'delivered',
            'bounced',
            'complained',
            'unsubscribed',
            'failed',
            'unknown',
            'rejected',
            'cancelled',
            'skipped',
            'blocked'
        )
    ),
    provider_message_id text,
    unsub_token uuid NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    opened_at timestamptz,
    clicked_at timestamptz,
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    lease_id uuid,
    lease_until timestamptz,
    next_attempt_at timestamptz,
    last_attempt_at timestamptz,
    sent_at timestamptz,
    reason text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, id),
    UNIQUE (workspace_id, edition_id, contact_id),
    FOREIGN KEY (workspace_id, edition_id) REFERENCES broadcast_editions(workspace_id, id),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);

CREATE INDEX broadcast_deliveries_queue
    ON broadcast_deliveries(edition_id, next_attempt_at, id)
    WHERE status = 'queued';
CREATE INDEX broadcast_deliveries_dispatching
    ON broadcast_deliveries(lease_until, id)
    WHERE status = 'dispatching';
CREATE INDEX broadcast_deliveries_provider_msg
    ON broadcast_deliveries(provider_message_id)
    WHERE provider_message_id IS NOT NULL;
CREATE INDEX broadcast_deliveries_contact
    ON broadcast_deliveries(workspace_id, contact_id, created_at DESC);

-- Enforce immutability of scheduled edition content and recipient snapshots at the database layer.
CREATE FUNCTION prevent_broadcast_edition_content_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.workspace_id IS DISTINCT FROM OLD.workspace_id
        OR NEW.id IS DISTINCT FROM OLD.id
        OR NEW.actor_id IS DISTINCT FROM OLD.actor_id
        OR NEW.topic IS DISTINCT FROM OLD.topic
        OR NEW.subject IS DISTINCT FROM OLD.subject
        OR NEW.heading IS DISTINCT FROM OLD.heading
        OR NEW.preheader IS DISTINCT FROM OLD.preheader
        OR NEW.body_text IS DISTINCT FROM OLD.body_text
        OR NEW.scheduled_at IS DISTINCT FROM OLD.scheduled_at
        OR NEW.max_recipients IS DISTINCT FROM OLD.max_recipients
        OR NEW.recipient_count IS DISTINCT FROM OLD.recipient_count
        OR NEW.snapshot_event_id IS DISTINCT FROM OLD.snapshot_event_id
        OR NEW.content_sha256 IS DISTINCT FROM OLD.content_sha256
    THEN
        RAISE EXCEPTION 'broadcast_editions content and schedule fields are immutable once created'
            USING ERRCODE = '23514';
    END IF;
    IF NEW.status IS DISTINCT FROM OLD.status
        AND NEW.updated_at IS NOT DISTINCT FROM OLD.updated_at
    THEN
        NEW.updated_at := clock_timestamp();
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER broadcast_editions_immutable_content
    BEFORE UPDATE ON broadcast_editions
    FOR EACH ROW EXECUTE FUNCTION prevent_broadcast_edition_content_mutation();

CREATE FUNCTION prevent_broadcast_delivery_snapshot_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.workspace_id IS DISTINCT FROM OLD.workspace_id
        OR NEW.id IS DISTINCT FROM OLD.id
        OR NEW.edition_id IS DISTINCT FROM OLD.edition_id
        OR NEW.contact_id IS DISTINCT FROM OLD.contact_id
        OR NEW.contact_version IS DISTINCT FROM OLD.contact_version
        OR NEW.subscription_updated_at IS DISTINCT FROM OLD.subscription_updated_at
        OR NEW.recipient IS DISTINCT FROM OLD.recipient
        OR NEW.topic IS DISTINCT FROM OLD.topic
        OR NEW.contact_name IS DISTINCT FROM OLD.contact_name
        OR NEW.contact_company IS DISTINCT FROM OLD.contact_company
        OR NEW.unsub_token IS DISTINCT FROM OLD.unsub_token
    THEN
        RAISE EXCEPTION 'broadcast_deliveries recipient snapshot and unsub_token are immutable'
            USING ERRCODE = '23514';
    END IF;
    IF NEW.status IS DISTINCT FROM OLD.status
        AND NEW.updated_at IS NOT DISTINCT FROM OLD.updated_at
    THEN
        NEW.updated_at := clock_timestamp();
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER broadcast_deliveries_immutable_snapshot
    BEFORE UPDATE ON broadcast_deliveries
    FOR EACH ROW EXECUTE FUNCTION prevent_broadcast_delivery_snapshot_mutation();
