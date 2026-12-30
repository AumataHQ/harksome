-- Additive only. Non-destructive, reversible contact merge aliasing for bulk CRM operations.
-- Duplicate contacts stay in `contacts` (suppressed) with all historical references intact;
-- active rows in `contact_aliases` map duplicate contacts to their canonical contact without
-- ever deleting rows or mutating append-only history.

CREATE TABLE contact_aliases (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    duplicate_contact_id uuid NOT NULL,
    canonical_contact_id uuid NOT NULL,
    duplicate_email text NOT NULL CHECK (
        duplicate_email = lower(btrim(duplicate_email))
        AND length(duplicate_email) BETWEEN 3 AND 320
    ),
    duplicate_was_suppressed boolean NOT NULL,
    merge_fields boolean NOT NULL DEFAULT false,
    canonical_before jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(canonical_before) = 'object'),
    reason text NOT NULL DEFAULT '' CHECK (octet_length(reason) <= 500),
    merged_by uuid NOT NULL,
    merged_at timestamptz NOT NULL DEFAULT now(),
    reverted_by uuid,
    reverted_at timestamptz,
    revert_reason text,
    PRIMARY KEY (workspace_id, id),
    CHECK (duplicate_contact_id <> canonical_contact_id),
    CHECK ((reverted_at IS NULL) = (reverted_by IS NULL)),
    CHECK (reverted_at IS NOT NULL OR revert_reason IS NULL),
    CHECK (revert_reason IS NULL OR octet_length(revert_reason) <= 500),
    FOREIGN KEY (workspace_id, duplicate_contact_id) REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, canonical_contact_id) REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, merged_by) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, reverted_by) REFERENCES actors(workspace_id, id)
);

-- At most one active (unreverted) alias per duplicate contact inside a workspace.
CREATE UNIQUE INDEX contact_aliases_active_duplicate
    ON contact_aliases(workspace_id, duplicate_contact_id)
    WHERE reverted_at IS NULL;

-- Fast lookup of all active aliases pointing to a canonical contact.
CREATE INDEX contact_aliases_active_canonical
    ON contact_aliases(workspace_id, canonical_contact_id, merged_at DESC, id)
    WHERE reverted_at IS NULL;

-- Fast lookup of active aliases by normalized duplicate email.
CREATE INDEX contact_aliases_active_email
    ON contact_aliases(workspace_id, duplicate_email)
    WHERE reverted_at IS NULL;

-- Audit timeline lookup per duplicate contact including reverted merges.
CREATE INDEX contact_aliases_history_duplicate
    ON contact_aliases(workspace_id, duplicate_contact_id, merged_at DESC, id);

-- Enforce non-destructive auditability and a flat, cycle-free depth-1 alias graph.
CREATE FUNCTION enforce_contact_alias_invariants() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'Contact alias records cannot be deleted'
            USING ERRCODE = '23514';
    END IF;

    IF TG_OP = 'INSERT' THEN
        IF NEW.reverted_at IS NULL THEN
            IF EXISTS (
                SELECT 1
                FROM contact_aliases a
                WHERE a.workspace_id = NEW.workspace_id
                  AND a.duplicate_contact_id = NEW.canonical_contact_id
                  AND a.reverted_at IS NULL
            ) THEN
                RAISE EXCEPTION 'Canonical contact is itself an active alias'
                    USING ERRCODE = '23514';
            END IF;

            IF EXISTS (
                SELECT 1
                FROM contact_aliases a
                WHERE a.workspace_id = NEW.workspace_id
                  AND a.canonical_contact_id = NEW.duplicate_contact_id
                  AND a.reverted_at IS NULL
            ) THEN
                RAISE EXCEPTION 'Duplicate contact already has active aliases pointing to it'
                    USING ERRCODE = '23514';
            END IF;
        END IF;
        RETURN NEW;
    END IF;

    -- TG_OP = 'UPDATE': only a one-way transition from active -> reverted is permitted.
    IF OLD.reverted_at IS NOT NULL THEN
        RAISE EXCEPTION 'Reverted contact alias cannot be modified'
            USING ERRCODE = '23514';
    END IF;

    IF NEW.workspace_id IS DISTINCT FROM OLD.workspace_id
        OR NEW.id IS DISTINCT FROM OLD.id
        OR NEW.duplicate_contact_id IS DISTINCT FROM OLD.duplicate_contact_id
        OR NEW.canonical_contact_id IS DISTINCT FROM OLD.canonical_contact_id
        OR NEW.duplicate_email IS DISTINCT FROM OLD.duplicate_email
        OR NEW.duplicate_was_suppressed IS DISTINCT FROM OLD.duplicate_was_suppressed
        OR NEW.merge_fields IS DISTINCT FROM OLD.merge_fields
        OR NEW.canonical_before IS DISTINCT FROM OLD.canonical_before
        OR NEW.reason IS DISTINCT FROM OLD.reason
        OR NEW.merged_by IS DISTINCT FROM OLD.merged_by
        OR NEW.merged_at IS DISTINCT FROM OLD.merged_at
    THEN
        RAISE EXCEPTION 'Contact alias identity and snapshot fields are immutable'
            USING ERRCODE = '23514';
    END IF;

    IF NEW.reverted_at IS NULL THEN
        RAISE EXCEPTION 'Contact alias update must record revert'
            USING ERRCODE = '23514';
    END IF;

    RETURN NEW;
END
$$;

CREATE TRIGGER contact_aliases_invariants
    BEFORE INSERT OR UPDATE OR DELETE ON contact_aliases
    FOR EACH ROW EXECUTE FUNCTION enforce_contact_alias_invariants();

-- Enforce tenant RLS and minimal non-destructive DML grants on the per-database tenant role.
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text := comet_tenant_role();
BEGIN
    EXECUTE pg_catalog.format('ALTER TABLE %I.contact_aliases ENABLE ROW LEVEL SECURITY', v_schema);
    IF EXISTS (
        SELECT 1
          FROM pg_catalog.pg_policies
         WHERE schemaname = v_schema
           AND tablename = 'contact_aliases'
           AND policyname = 'comet_tenant_isolation'
    ) THEN
        EXECUTE pg_catalog.format(
            'DROP POLICY comet_tenant_isolation ON %I.contact_aliases',
            v_schema
        );
    END IF;
    EXECUTE pg_catalog.format(
        'CREATE POLICY comet_tenant_isolation ON %I.contact_aliases FOR ALL TO %I '
        || 'USING (workspace_id = %I.comet_current_workspace_id()) '
        || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
        v_schema,
        v_role,
        v_schema,
        v_schema
    );
    -- Non-destructive: SELECT, INSERT, UPDATE only (no DELETE grant).
    EXECUTE pg_catalog.format(
        'GRANT SELECT, INSERT, UPDATE ON TABLE %I.contact_aliases TO %I',
        v_schema,
        v_role
    );
END
$$;
