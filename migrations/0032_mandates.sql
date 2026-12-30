-- Additive only. Explicit owner-granted, expiring per-operation, per-agent mandates
-- for MCP access to privileged UI operations, plus append-only per-request audit logging.

CREATE TABLE agent_mandates (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    organization_id uuid NOT NULL REFERENCES organizations(id),
    workspace_id uuid NOT NULL REFERENCES workspaces(id),
    agent_id uuid NOT NULL,
    operation text NOT NULL CHECK (
        operation = btrim(operation)
        AND octet_length(operation) BETWEEN 1 AND 128
        AND operation !~ '[[:cntrl:]]'
    ),
    granted_by uuid NOT NULL,
    granted_by_email text NOT NULL CHECK (
        granted_by_email = lower(btrim(granted_by_email))
        AND length(granted_by_email) BETWEEN 3 AND 320
    ),
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz,
    revoked_by uuid,
    CHECK (agent_id <> granted_by),
    CHECK ((revoked_at IS NULL) = (revoked_by IS NULL)),
    FOREIGN KEY (workspace_id, agent_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, granted_by) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, revoked_by) REFERENCES actors(workspace_id, id)
);

CREATE UNIQUE INDEX agent_mandates_active_unique
    ON agent_mandates(workspace_id, agent_id, operation)
    WHERE revoked_at IS NULL;

CREATE INDEX agent_mandates_workspace_agent
    ON agent_mandates(workspace_id, agent_id, created_at DESC);

CREATE INDEX agent_mandates_org_workspace
    ON agent_mandates(organization_id, workspace_id, created_at DESC);

-- Preserve non-destructive mandate history: rows cannot be deleted, revoked rows are final,
-- and identity/grantor fields are immutable.
CREATE FUNCTION enforce_agent_mandate_immutability() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'Agent mandate records cannot be deleted'
            USING ERRCODE = '23514';
    END IF;
    IF OLD.revoked_at IS NOT NULL THEN
        RAISE EXCEPTION 'Revoked agent mandate cannot be modified'
            USING ERRCODE = '23514';
    END IF;
    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.organization_id IS DISTINCT FROM OLD.organization_id
        OR NEW.workspace_id IS DISTINCT FROM OLD.workspace_id
        OR NEW.agent_id IS DISTINCT FROM OLD.agent_id
        OR NEW.operation IS DISTINCT FROM OLD.operation
        OR NEW.granted_by IS DISTINCT FROM OLD.granted_by
        OR NEW.granted_by_email IS DISTINCT FROM OLD.granted_by_email
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'Agent mandate identity fields are immutable'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER agent_mandates_immutability
    BEFORE UPDATE OR DELETE ON agent_mandates
    FOR EACH ROW EXECUTE FUNCTION enforce_agent_mandate_immutability();

-- Append-only per-request audit trail for mandate grants, revocations, and authorization checks.
-- Stores identifiers and bounded operation/reason codes only, never secrets or credentials.
CREATE TABLE agent_mandate_audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    organization_id uuid REFERENCES organizations(id),
    workspace_id uuid NOT NULL,
    mandate_id uuid REFERENCES agent_mandates(id),
    grantor_id uuid,
    agent_id uuid NOT NULL,
    action text NOT NULL CHECK (action IN ('grant', 'revoke', 'authorize')),
    operation text NOT NULL CHECK (
        octet_length(operation) <= 128
        AND operation !~ '[[:cntrl:]]'
    ),
    outcome text NOT NULL CHECK (outcome IN ('allowed', 'denied')),
    reason text CHECK (
        reason IS NULL
        OR (octet_length(reason) BETWEEN 1 AND 64 AND reason !~ '[[:cntrl:]]')
    ),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK (outcome = 'allowed' OR reason IS NOT NULL)
);

CREATE INDEX agent_mandate_audit_workspace
    ON agent_mandate_audit(workspace_id, id DESC);

CREATE INDEX agent_mandate_audit_agent
    ON agent_mandate_audit(workspace_id, agent_id, id DESC);

CREATE INDEX agent_mandate_audit_org
    ON agent_mandate_audit(organization_id, id DESC)
    WHERE organization_id IS NOT NULL;

CREATE TRIGGER append_only
    BEFORE UPDATE OR DELETE ON agent_mandate_audit
    FOR EACH ROW EXECUTE FUNCTION refuse_history_change();

-- Defense-in-depth RLS on mandate tables with zero privileges granted to the scoped tenant role,
-- preventing tenant-scoped CRM or MCP queries from inspecting or tampering with grants/audit.
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text;
    v_tbl text;
    v_seq text;
BEGIN
    FOREACH v_tbl IN ARRAY ARRAY['agent_mandates', 'agent_mandate_audit']
    LOOP
        EXECUTE pg_catalog.format('ALTER TABLE %I.%I ENABLE ROW LEVEL SECURITY', v_schema, v_tbl);
    END LOOP;

    IF pg_catalog.to_regprocedure(pg_catalog.format('%I.comet_tenant_role()', v_schema)) IS NOT NULL
       AND pg_catalog.to_regprocedure(
           pg_catalog.format('%I.comet_current_workspace_id()', v_schema)
       ) IS NOT NULL
    THEN
        EXECUTE pg_catalog.format('SELECT %I.comet_tenant_role()', v_schema) INTO v_role;
        IF v_role IS NOT NULL AND v_role ~ '^comet_rls_[0-9a-f]{24}$' THEN
            FOREACH v_tbl IN ARRAY ARRAY['agent_mandates', 'agent_mandate_audit']
            LOOP
                IF EXISTS (
                    SELECT 1
                      FROM pg_catalog.pg_policies
                     WHERE schemaname = v_schema
                       AND tablename = v_tbl
                       AND policyname = 'comet_tenant_isolation'
                ) THEN
                    EXECUTE pg_catalog.format(
                        'DROP POLICY comet_tenant_isolation ON %I.%I',
                        v_schema,
                        v_tbl
                    );
                END IF;
                EXECUTE pg_catalog.format(
                    'CREATE POLICY comet_tenant_isolation ON %I.%I FOR ALL TO %I '
                    || 'USING (workspace_id = %I.comet_current_workspace_id()) '
                    || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
                    v_schema,
                    v_tbl,
                    v_role,
                    v_schema,
                    v_schema
                );
                EXECUTE pg_catalog.format(
                    'REVOKE ALL ON TABLE %I.%I FROM %I',
                    v_schema,
                    v_tbl,
                    v_role
                );
            END LOOP;

            v_seq := pg_catalog.pg_get_serial_sequence(
                pg_catalog.format('%I.agent_mandate_audit', v_schema),
                'id'
            );
            IF v_seq IS NOT NULL THEN
                EXECUTE pg_catalog.format('REVOKE ALL ON SEQUENCE %s FROM %I', v_seq, v_role);
            END IF;
        END IF;
    END IF;
END
$$;
