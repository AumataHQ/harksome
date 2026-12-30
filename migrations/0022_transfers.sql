-- Additive only. Two-party, locked, single-use expiring workspace transfers from an agency
-- organization to an enabled workspace admin, spinning the managed workspace out into a new
-- direct trial organization without destructive history changes.

CREATE TABLE workspace_transfers (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id uuid NOT NULL REFERENCES workspaces(id),
    from_organization_id uuid NOT NULL REFERENCES organizations(id),
    to_organization_id uuid REFERENCES organizations(id),
    initiated_by_actor_id uuid NOT NULL,
    initiated_by_email text NOT NULL CHECK (
        initiated_by_email = lower(btrim(initiated_by_email))
        AND length(initiated_by_email) BETWEEN 3 AND 320
    ),
    recipient_actor_id uuid NOT NULL,
    recipient_email text NOT NULL CHECK (
        recipient_email = lower(btrim(recipient_email))
        AND length(recipient_email) BETWEEN 3 AND 320
    ),
    status text NOT NULL DEFAULT 'pending' CHECK (
        status IN ('pending', 'accepted', 'expired', 'superseded', 'cancelled')
    ),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    accepted_at timestamptz,
    invalidated_at timestamptz,
    invalidated_reason text,
    CHECK (initiated_by_actor_id <> recipient_actor_id),
    CHECK (initiated_by_email <> recipient_email),
    CHECK (from_organization_id IS DISTINCT FROM to_organization_id),
    CHECK ((status = 'accepted') = (accepted_at IS NOT NULL)),
    CHECK ((status = 'accepted') = (to_organization_id IS NOT NULL)),
    CHECK (
        (status IN ('expired', 'superseded', 'cancelled'))
        = (invalidated_at IS NOT NULL)
    ),
    CHECK ((invalidated_at IS NULL) = (invalidated_reason IS NULL)),
    CHECK (accepted_at IS NULL OR invalidated_at IS NULL),
    FOREIGN KEY (workspace_id, initiated_by_actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, recipient_actor_id) REFERENCES actors(workspace_id, id)
);

-- At most one active pending transfer offer per workspace at any time.
CREATE UNIQUE INDEX workspace_transfers_one_pending
    ON workspace_transfers(workspace_id)
    WHERE status = 'pending';

-- Fast lookup of pending offers addressed to an active member in the current workspace.
CREATE INDEX workspace_transfers_pending_recipient
    ON workspace_transfers(workspace_id, recipient_actor_id, created_at DESC)
    WHERE status = 'pending';

CREATE INDEX workspace_transfers_from_org
    ON workspace_transfers(from_organization_id, created_at DESC);

-- Enforce single-use finality and non-destructive history on workspace transfer offers.
CREATE FUNCTION enforce_workspace_transfer_immutability() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'Workspace transfer records cannot be deleted'
            USING ERRCODE = '23514';
    END IF;
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'Finalized workspace transfer cannot be modified'
            USING ERRCODE = '23514';
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.workspace_id IS DISTINCT FROM OLD.workspace_id
        OR NEW.from_organization_id IS DISTINCT FROM OLD.from_organization_id
        OR NEW.initiated_by_actor_id IS DISTINCT FROM OLD.initiated_by_actor_id
        OR NEW.initiated_by_email IS DISTINCT FROM OLD.initiated_by_email
        OR NEW.recipient_actor_id IS DISTINCT FROM OLD.recipient_actor_id
        OR NEW.recipient_email IS DISTINCT FROM OLD.recipient_email
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'Workspace transfer offer parties are immutable'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER workspace_transfers_immutability
    BEFORE UPDATE OR DELETE ON workspace_transfers
    FOR EACH ROW EXECUTE FUNCTION enforce_workspace_transfer_immutability();
