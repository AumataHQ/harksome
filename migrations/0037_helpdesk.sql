-- Additive only. In-app customer support and pricing-interest requests for signed-in
-- human workspace members, including expired organizations. No outbound delivery.

CREATE TABLE helpdesk_requests (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    workspace_id uuid NOT NULL,
    actor_id uuid NOT NULL,
    request_id uuid NOT NULL,
    topic text NOT NULL CHECK (topic IN ('starter', 'agency', 'support', 'privacy')),
    message text NOT NULL CHECK (
        message = btrim(message)
        AND octet_length(message) BETWEEN 1 AND 4000
        AND message !~ '[[:cntrl:]]'
    ),
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'replied')),
    reply text CHECK (
        reply IS NULL
        OR (
            reply = btrim(reply)
            AND octet_length(reply) BETWEEN 1 AND 4000
            AND reply !~ '[[:cntrl:]]'
        )
    ),
    created_at timestamptz NOT NULL DEFAULT now(),
    replied_at timestamptz,
    UNIQUE (workspace_id, actor_id, request_id),
    FOREIGN KEY (workspace_id, actor_id) REFERENCES actors(workspace_id, id),
    CHECK ((status = 'replied') = (reply IS NOT NULL)),
    CHECK ((reply IS NULL) = (replied_at IS NULL))
);

CREATE INDEX helpdesk_requests_requester_recent
    ON helpdesk_requests (workspace_id, actor_id, created_at DESC, id DESC);

CREATE INDEX helpdesk_requests_queue
    ON helpdesk_requests (status, created_at DESC, id DESC);

CREATE INDEX helpdesk_requests_rate
    ON helpdesk_requests (workspace_id, actor_id, created_at DESC);

-- Defense-in-depth RLS with zero tenant-role grants. Helpdesk handlers and the
-- operator CLI use the unscoped connection role and always filter by requester.
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text;
BEGIN
    EXECUTE pg_catalog.format(
        'ALTER TABLE %I.helpdesk_requests ENABLE ROW LEVEL SECURITY',
        v_schema
    );

    IF pg_catalog.to_regprocedure(pg_catalog.format('%I.comet_tenant_role()', v_schema)) IS NOT NULL
       AND pg_catalog.to_regprocedure(
           pg_catalog.format('%I.comet_current_workspace_id()', v_schema)
       ) IS NOT NULL
    THEN
        EXECUTE pg_catalog.format('SELECT %I.comet_tenant_role()', v_schema) INTO v_role;
        IF v_role IS NOT NULL AND v_role ~ '^comet_rls_[0-9a-f]{24}$' THEN
            IF EXISTS (
                SELECT 1
                  FROM pg_catalog.pg_policies
                 WHERE schemaname = v_schema
                   AND tablename = 'helpdesk_requests'
                   AND policyname = 'comet_tenant_isolation'
            ) THEN
                EXECUTE pg_catalog.format(
                    'DROP POLICY comet_tenant_isolation ON %I.helpdesk_requests',
                    v_schema
                );
            END IF;
            EXECUTE pg_catalog.format(
                'CREATE POLICY comet_tenant_isolation ON %I.helpdesk_requests FOR ALL TO %I '
                || 'USING (workspace_id = %I.comet_current_workspace_id()) '
                || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
                v_schema,
                v_role,
                v_schema,
                v_schema
            );
            EXECUTE pg_catalog.format(
                'REVOKE ALL ON TABLE %I.helpdesk_requests FROM %I',
                v_schema,
                v_role
            );
        END IF;
    END IF;
END
$$;
