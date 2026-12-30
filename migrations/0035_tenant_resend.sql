-- Additive only. Enable tenant RLS read access on workspace_sender_domains so
-- tenant-scoped CRM transactions (newsletter_authorize, newsletter_report,
-- outreach snapshot) can verify a workspace's own sending domain under
-- comet_tenant_role() without granting write privileges or exposing other
-- workspaces. Also index broadcast_deliveries by (workspace_id, provider_message_id)
-- for tenant-scoped webhook correlation across colliding provider IDs.

CREATE INDEX IF NOT EXISTS broadcast_deliveries_workspace_provider_msg
    ON broadcast_deliveries(workspace_id, provider_message_id)
    WHERE provider_message_id IS NOT NULL;

DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text;
BEGIN
    IF pg_catalog.to_regprocedure(pg_catalog.format('%I.comet_tenant_role()', v_schema)) IS NOT NULL THEN
        EXECUTE pg_catalog.format('SELECT %I.comet_tenant_role()', v_schema) INTO v_role;
        IF v_role IS NOT NULL AND v_role ~ '^comet_rls_[0-9a-f]{24}$' THEN
            EXECUTE pg_catalog.format(
                'ALTER TABLE %I.workspace_sender_domains ENABLE ROW LEVEL SECURITY',
                v_schema
            );
            IF EXISTS (
                SELECT 1
                  FROM pg_catalog.pg_policies
                 WHERE schemaname = v_schema
                   AND tablename = 'workspace_sender_domains'
                   AND policyname = 'comet_tenant_isolation'
            ) THEN
                EXECUTE pg_catalog.format(
                    'DROP POLICY comet_tenant_isolation ON %I.workspace_sender_domains',
                    v_schema
                );
            END IF;
            EXECUTE pg_catalog.format(
                'CREATE POLICY comet_tenant_isolation ON %I.workspace_sender_domains FOR ALL TO %I '
                || 'USING (workspace_id = %I.comet_current_workspace_id()) '
                || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
                v_schema,
                v_role,
                v_schema,
                v_schema
            );
            EXECUTE pg_catalog.format(
                'REVOKE ALL ON TABLE %I.workspace_sender_domains FROM %I',
                v_schema,
                v_role
            );
            EXECUTE pg_catalog.format(
                'GRANT SELECT ON TABLE %I.workspace_sender_domains TO %I',
                v_schema,
                v_role
            );

            -- Keep domain registration claims strictly server-only (zero tenant grants).
            EXECUTE pg_catalog.format(
                'ALTER TABLE %I.sender_domain_claims ENABLE ROW LEVEL SECURITY',
                v_schema
            );
            IF EXISTS (
                SELECT 1
                  FROM pg_catalog.pg_policies
                 WHERE schemaname = v_schema
                   AND tablename = 'sender_domain_claims'
                   AND policyname = 'comet_tenant_isolation'
            ) THEN
                EXECUTE pg_catalog.format(
                    'DROP POLICY comet_tenant_isolation ON %I.sender_domain_claims',
                    v_schema
                );
            END IF;
            EXECUTE pg_catalog.format(
                'CREATE POLICY comet_tenant_isolation ON %I.sender_domain_claims FOR ALL TO %I '
                || 'USING (workspace_id = %I.comet_current_workspace_id()) '
                || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
                v_schema,
                v_role,
                v_schema,
                v_schema
            );
            EXECUTE pg_catalog.format(
                'REVOKE ALL ON TABLE %I.sender_domain_claims FROM %I',
                v_schema,
                v_role
            );
        ELSE
            RAISE EXCEPTION 'Invalid Comet tenant role';
        END IF;
    ELSE
        RAISE EXCEPTION 'Missing Comet tenant role';
    END IF;
END
$$;
