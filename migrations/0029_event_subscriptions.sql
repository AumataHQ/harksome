-- Additive only. Persistent, tenant- and agent-scoped MCP event subscriptions with explicit
-- acknowledgement cursors and PostgreSQL NOTIFY wakeups for bounded long-polling.
-- Pull-only: no webhook URLs or outbound push destinations are stored or supported.

CREATE TABLE event_subscriptions (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id uuid NOT NULL,
    actor_id uuid NOT NULL,
    name text CHECK (
        name IS NULL
        OR (
            name = btrim(name)
            AND octet_length(name) BETWEEN 1 AND 120
        )
    ),
    kinds text[] NOT NULL DEFAULT '{}'::text[] CHECK (cardinality(kinds) <= 50),
    kind_prefixes text[] NOT NULL DEFAULT '{}'::text[] CHECK (cardinality(kind_prefixes) <= 20),
    contact_id uuid,
    exclude_self boolean NOT NULL DEFAULT false,
    ack_cursor bigint NOT NULL DEFAULT 0 CHECK (ack_cursor >= 0),
    delivered_cursor bigint NOT NULL DEFAULT 0 CHECK (delivered_cursor >= ack_cursor),
    scanned_cursor bigint NOT NULL DEFAULT 0 CHECK (scanned_cursor >= ack_cursor),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    last_pulled_at timestamptz,
    last_acked_at timestamptz,
    revoked_at timestamptz,
    FOREIGN KEY (workspace_id, actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);

-- Optional human-readable label is unique among active subscriptions for the same agent.
CREATE UNIQUE INDEX event_subscriptions_active_name
    ON event_subscriptions(workspace_id, actor_id, name)
    WHERE revoked_at IS NULL AND name IS NOT NULL;

CREATE INDEX event_subscriptions_actor_id
    ON event_subscriptions(workspace_id, actor_id, id);

CREATE INDEX event_subscriptions_actor_active
    ON event_subscriptions(workspace_id, actor_id, id)
    WHERE revoked_at IS NULL;

-- Supporting forward-scan indexes for filtered event pulls.
CREATE INDEX events_workspace_kind_id
    ON events(workspace_id, kind, id);

CREATE INDEX events_workspace_contact_asc
    ON events(workspace_id, contact_id, id)
    WHERE contact_id IS NOT NULL;

-- Lightweight commit-time notifications for long-polling MCP subscribers.
-- PostgreSQL deduplicates identical (channel, payload) notifications per transaction and
-- discards them on rollback.
CREATE OR REPLACE FUNCTION comet_notify_workspace_event()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    PERFORM pg_catalog.pg_notify('comet_events', NEW.workspace_id::text);
    RETURN NULL;
END;
$$;

-- Wake active subscribers across workspaces whenever any actor is disabled (including
-- cross-workspace agency source agents or linking owners). Payload carries no PII.
CREATE OR REPLACE FUNCTION comet_notify_actor_disabled()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    PERFORM pg_catalog.pg_notify('comet_events', '*');
    RETURN NULL;
END;
$$;

-- Wake subscribers in a linked target workspace immediately when an agency link is revoked.
CREATE OR REPLACE FUNCTION comet_notify_agency_link_revoked()
RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    PERFORM pg_catalog.pg_notify('comet_events', NEW.target_workspace_id::text);
    RETURN NULL;
END;
$$;

CREATE TRIGGER events_notify_subscribers
    AFTER INSERT ON events
    FOR EACH ROW
    EXECUTE FUNCTION comet_notify_workspace_event();

CREATE TRIGGER event_subscriptions_notify_revoked
    AFTER UPDATE OF revoked_at ON event_subscriptions
    FOR EACH ROW
    WHEN (OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL)
    EXECUTE FUNCTION comet_notify_workspace_event();

CREATE TRIGGER actors_notify_disabled
    AFTER UPDATE OF enabled ON actors
    FOR EACH ROW
    WHEN (OLD.enabled IS TRUE AND NEW.enabled IS FALSE)
    EXECUTE FUNCTION comet_notify_actor_disabled();

CREATE TRIGGER agency_agent_links_notify_revoked
    AFTER UPDATE OF revoked_at ON agency_agent_links
    FOR EACH ROW
    WHEN (OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL)
    EXECUTE FUNCTION comet_notify_agency_link_revoked();

-- Enforce tenant row-level security and minimal DML grants for the non-BYPASSRLS tenant role.
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text := comet_tenant_role();
BEGIN
    EXECUTE pg_catalog.format(
        'ALTER TABLE %I.event_subscriptions ENABLE ROW LEVEL SECURITY',
        v_schema
    );
    IF EXISTS (
        SELECT 1
          FROM pg_catalog.pg_policies
         WHERE schemaname = v_schema
           AND tablename = 'event_subscriptions'
           AND policyname = 'comet_tenant_isolation'
    ) THEN
        EXECUTE pg_catalog.format(
            'DROP POLICY comet_tenant_isolation ON %I.event_subscriptions',
            v_schema
        );
    END IF;
    EXECUTE pg_catalog.format(
        'CREATE POLICY comet_tenant_isolation ON %I.event_subscriptions FOR ALL TO %I '
        || 'USING (workspace_id = %I.comet_current_workspace_id()) '
        || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
        v_schema,
        v_role,
        v_schema,
        v_schema
    );
    EXECUTE pg_catalog.format(
        'GRANT SELECT, INSERT, UPDATE ON TABLE %I.event_subscriptions TO %I',
        v_schema,
        v_role
    );
    EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.comet_notify_workspace_event() TO %I',
        v_schema,
        v_role
    );
    EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.comet_notify_actor_disabled() TO %I',
        v_schema,
        v_role
    );
END
$$;
