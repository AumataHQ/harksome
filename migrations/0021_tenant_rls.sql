-- Additive only. Enforce PostgreSQL row-level security for tenant-scoped CRM transactions via
-- an actual non-BYPASSRLS, non-owner per-database role activated per transaction with
-- `SET LOCAL ROLE` and transaction-local `set_config('comet.workspace_id', ..., true)`.
--
-- Background workers, auth/login, webhooks and provisioning keep using the default connection
-- role unscoped (no FORCE ROW LEVEL SECURITY, no default session role changes).

CREATE OR REPLACE FUNCTION comet_current_workspace_id()
RETURNS uuid
LANGUAGE sql
STABLE
AS $$
    SELECT CASE
        WHEN pg_catalog.current_setting('comet.workspace_id', true)
             ~ '^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$'
         AND pg_catalog.current_setting('comet.workspace_id', true)::uuid
             <> '00000000-0000-0000-0000-000000000000'::uuid
        THEN pg_catalog.current_setting('comet.workspace_id', true)::uuid
        ELSE NULL::uuid
    END
$$;

DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text := 'comet_rls_' || substr(
        pg_catalog.encode(
            pg_catalog.sha256(
                pg_catalog.convert_to(
                    pg_catalog.current_database() || '/' || v_schema || '/' || current_user,
                    'UTF8'
                )
            ),
            'hex'
        ),
        1,
        24
    );
    v_super boolean;
    v_bypass boolean;
    v_login boolean;
    v_createrole boolean;
    v_createdb boolean;
    v_repl boolean;
    v_tbl text;
    v_seq text;
    v_entry record;
BEGIN
    PERFORM pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended(v_role, 9021));

    BEGIN
        EXECUTE pg_catalog.format(
            'CREATE ROLE %I NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION NOBYPASSRLS',
            v_role
        );
    EXCEPTION
        WHEN duplicate_object OR unique_violation THEN
            NULL;
    END;

    SELECT r.rolsuper, r.rolbypassrls, r.rolcanlogin, r.rolcreaterole, r.rolcreatedb, r.rolreplication
      INTO v_super, v_bypass, v_login, v_createrole, v_createdb, v_repl
      FROM pg_catalog.pg_roles r
     WHERE r.rolname = v_role;

    IF NOT FOUND OR v_super OR v_bypass OR v_login OR v_createrole OR v_createdb OR v_repl THEN
        RAISE EXCEPTION 'tenant RLS role % has unexpected privileges', v_role;
    END IF;

    -- PostgreSQL 16+ CREATEROLE creators hold ADMIN OPTION with SET FALSE by default.
    -- Grant SET TRUE without INHERIT so regular DB owners can SET LOCAL ROLE while leaving
    -- default session privileges untouched. Superusers already satisfy pg_has_role(..., 'SET').
    IF NOT pg_catalog.pg_has_role(current_user, v_role, 'SET') THEN
        EXECUTE pg_catalog.format(
            'GRANT %I TO %I WITH INHERIT FALSE, SET TRUE',
            v_role,
            current_user
        );
    END IF;

    -- Store the configured role inside the database so cloned databases (e.g. SQLx test DB
    -- clones created via CREATE DATABASE ... TEMPLATE ...) resolve the exact role that holds
    -- their cloned grants and RLS policies even though current_database() changed.
    EXECUTE pg_catalog.format(
        'CREATE OR REPLACE FUNCTION %I.comet_tenant_role() RETURNS text LANGUAGE sql IMMUTABLE AS $fn$ SELECT %L::text $fn$',
        v_schema,
        v_role
    );

    -- SECURITY INVOKER helper so SET LOCAL ROLE persists for the rest of the caller's transaction.
    EXECUTE pg_catalog.format($ddl$
        CREATE OR REPLACE FUNCTION %1$I.comet_enter_tenant_scope(p_workspace_id uuid)
        RETURNS text
        LANGUAGE plpgsql
        VOLATILE
        AS $fn$
        DECLARE
            v_target_role text := %1$I.comet_tenant_role();
            v_existing text := pg_catalog.current_setting('comet.workspace_id', true);
            v_is_super boolean;
            v_is_bypass boolean;
            v_is_login boolean;
        BEGIN
            IF p_workspace_id IS NULL
               OR p_workspace_id = '00000000-0000-0000-0000-000000000000'::uuid
            THEN
                RAISE EXCEPTION 'tenant scope requires a non-nil workspace_id'
                    USING ERRCODE = '22023';
            END IF;

            IF v_target_role IS NULL OR v_target_role !~ '^comet_rls_[0-9a-f]{24}$' THEN
                RAISE EXCEPTION 'invalid tenant role configuration'
                    USING ERRCODE = '42501';
            END IF;

            SELECT r.rolsuper, r.rolbypassrls, r.rolcanlogin
              INTO v_is_super, v_is_bypass, v_is_login
              FROM pg_catalog.pg_roles r
             WHERE r.rolname = v_target_role;

            IF NOT FOUND OR v_is_super OR v_is_bypass OR v_is_login THEN
                RAISE EXCEPTION 'tenant role %% is missing or over-privileged', v_target_role
                    USING ERRCODE = '42501';
            END IF;

            IF v_existing IS NOT NULL AND v_existing <> '' AND v_existing <> p_workspace_id::text THEN
                RAISE EXCEPTION 'tenant scope already active for a different workspace'
                    USING ERRCODE = '42501';
            END IF;

            PERFORM pg_catalog.set_config('comet.workspace_id', p_workspace_id::text, true);
            IF current_user <> v_target_role THEN
                EXECUTE pg_catalog.format('SET LOCAL ROLE %%I', v_target_role);
            END IF;

            RETURN v_target_role;
        END
        $fn$
    $ddl$, v_schema);

    EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO %I', v_schema, v_role);
    EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.comet_current_workspace_id() TO %I',
        v_schema,
        v_role
    );
    EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.comet_tenant_role() TO %I',
        v_schema,
        v_role
    );
    EXECUTE pg_catalog.format(
        'GRANT EXECUTE ON FUNCTION %I.comet_enter_tenant_scope(uuid) TO %I',
        v_schema,
        v_role
    );
    IF pg_catalog.to_regprocedure(
        pg_catalog.format('%I.next_open(timestamptz,text,time,time,smallint[])', v_schema)
    ) IS NOT NULL THEN
        EXECUTE pg_catalog.format(
            'GRANT EXECUTE ON FUNCTION %I.next_open(timestamptz, text, time, time, smallint[]) TO %I',
            v_schema,
            v_role
        );
    END IF;

    -- workspaces(id): tenant requests can only read their own workspace; provisioning stays unscoped.
    EXECUTE pg_catalog.format('ALTER TABLE %I.workspaces ENABLE ROW LEVEL SECURITY', v_schema);
    IF EXISTS (
        SELECT 1
          FROM pg_catalog.pg_policies
         WHERE schemaname = v_schema
           AND tablename = 'workspaces'
           AND policyname = 'comet_tenant_isolation'
    ) THEN
        EXECUTE pg_catalog.format('DROP POLICY comet_tenant_isolation ON %I.workspaces', v_schema);
    END IF;
    EXECUTE pg_catalog.format(
        'CREATE POLICY comet_tenant_isolation ON %I.workspaces FOR ALL TO %I '
        || 'USING (id = %I.comet_current_workspace_id()) '
        || 'WITH CHECK (id = %I.comet_current_workspace_id())',
        v_schema,
        v_role,
        v_schema,
        v_schema
    );
    EXECUTE pg_catalog.format('GRANT SELECT ON TABLE %I.workspaces TO %I', v_schema, v_role);

    -- Core CRM tables with workspace_id: RLS plus minimal per-table DML grants.
    FOR v_entry IN
        SELECT * FROM (VALUES
            ('actors',                    'SELECT, INSERT, UPDATE'),
            ('contacts',                  'SELECT, INSERT, UPDATE'),
            ('goals',                     'SELECT, INSERT, UPDATE'),
            ('actions',                   'SELECT, INSERT, UPDATE'),
            ('events',                    'SELECT, INSERT'),
            ('wakeups',                   'SELECT, INSERT, UPDATE'),
            ('commands',                  'SELECT, INSERT'),
            ('records',                   'SELECT, INSERT, UPDATE'),
            ('record_contacts',           'SELECT, INSERT, DELETE'),
            ('subscriptions',             'SELECT, INSERT, UPDATE, DELETE'),
            ('editions',                  'SELECT, INSERT'),
            ('sender_accounts',           'SELECT, INSERT, UPDATE'),
            ('contact_addresses',         'SELECT, INSERT, UPDATE'),
            ('audiences',                 'SELECT, INSERT, UPDATE'),
            ('audience_members',          'SELECT, INSERT, UPDATE'),
            ('campaigns',                 'SELECT, INSERT, UPDATE'),
            ('outreach_plans',            'SELECT, INSERT, UPDATE'),
            ('plan_touches',              'SELECT, INSERT, DELETE'),
            ('sender_versions',           'SELECT, INSERT'),
            ('audience_versions',         'SELECT, INSERT'),
            ('campaign_versions',         'SELECT, INSERT'),
            ('plan_versions',             'SELECT, INSERT'),
            ('plan_decisions',            'SELECT, INSERT, UPDATE'),
            ('agent_delegations',         'SELECT, INSERT, UPDATE, DELETE'),
            ('system_actors',             'SELECT, INSERT'),
            ('delivery_jobs',             'SELECT, UPDATE'),
            ('touch_holds',               'SELECT'),
            ('unipile_accounts',          'SELECT, INSERT, UPDATE'),
            ('unipile_connect_sessions',  'SELECT, INSERT, UPDATE'),
            ('unipile_deliveries',        'SELECT'),
            ('dispatch_guards',           'SELECT, UPDATE'),
            ('campaign_grants',           'SELECT, INSERT, UPDATE'),
            ('campaign_grant_versions',   'SELECT, INSERT'),
            ('campaign_grant_recipients', 'SELECT, INSERT, UPDATE'),
            ('campaign_grant_usage',      'SELECT, INSERT'),
            ('campaign_grant_contacts',   'SELECT, INSERT'),
            ('broadcast_editions',        'SELECT, INSERT, UPDATE'),
            ('broadcast_deliveries',      'SELECT, INSERT, UPDATE'),
            ('ses_suppressions',          'SELECT'),
            ('linkedin_invitations',      'SELECT, INSERT, UPDATE')
        ) AS t(tbl, privs)
    LOOP
        EXECUTE pg_catalog.format('ALTER TABLE %I.%I ENABLE ROW LEVEL SECURITY', v_schema, v_entry.tbl);
        IF EXISTS (
            SELECT 1
              FROM pg_catalog.pg_policies
             WHERE schemaname = v_schema
               AND tablename = v_entry.tbl
               AND policyname = 'comet_tenant_isolation'
        ) THEN
            EXECUTE pg_catalog.format('DROP POLICY comet_tenant_isolation ON %I.%I', v_schema, v_entry.tbl);
        END IF;
        EXECUTE pg_catalog.format(
            'CREATE POLICY comet_tenant_isolation ON %I.%I FOR ALL TO %I '
            || 'USING (workspace_id = %I.comet_current_workspace_id()) '
            || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
            v_schema,
            v_entry.tbl,
            v_role,
            v_schema,
            v_schema
        );
        EXECUTE pg_catalog.format('GRANT %s ON TABLE %I.%I TO %I', v_entry.privs, v_schema, v_entry.tbl, v_role);
    END LOOP;

    -- Shared 0019 table when present: isolate reads to the active workspace; writes stay unscoped.
    IF pg_catalog.to_regclass(pg_catalog.format('%I.workspace_members', v_schema)) IS NOT NULL THEN
        EXECUTE pg_catalog.format('ALTER TABLE %I.workspace_members ENABLE ROW LEVEL SECURITY', v_schema);
        IF EXISTS (
            SELECT 1
              FROM pg_catalog.pg_policies
             WHERE schemaname = v_schema
               AND tablename = 'workspace_members'
               AND policyname = 'comet_tenant_isolation'
        ) THEN
            EXECUTE pg_catalog.format('DROP POLICY comet_tenant_isolation ON %I.workspace_members', v_schema);
        END IF;
        EXECUTE pg_catalog.format(
            'CREATE POLICY comet_tenant_isolation ON %I.workspace_members FOR ALL TO %I '
            || 'USING (workspace_id = %I.comet_current_workspace_id()) '
            || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
            v_schema,
            v_role,
            v_schema,
            v_schema
        );
        EXECUTE pg_catalog.format('GRANT SELECT ON TABLE %I.workspace_members TO %I', v_schema, v_role);
    END IF;

    -- Defense-in-depth RLS on webhook/ingress tables with workspace_id; no tenant grants.
    FOREACH v_tbl IN ARRAY ARRAY[
        'inbound_threads',
        'inbound_events',
        'unipile_account_callbacks',
        'ses_events',
        'linkedin_relation_events'
    ]
    LOOP
        EXECUTE pg_catalog.format('ALTER TABLE %I.%I ENABLE ROW LEVEL SECURITY', v_schema, v_tbl);
        IF EXISTS (
            SELECT 1
              FROM pg_catalog.pg_policies
             WHERE schemaname = v_schema
               AND tablename = v_tbl
               AND policyname = 'comet_tenant_isolation'
        ) THEN
            EXECUTE pg_catalog.format('DROP POLICY comet_tenant_isolation ON %I.%I', v_schema, v_tbl);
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
    END LOOP;

    -- Identity sequences for tenant-insertable tables.
    FOREACH v_tbl IN ARRAY ARRAY['events', 'plan_decisions']
    LOOP
        v_seq := pg_catalog.pg_get_serial_sequence(pg_catalog.format('%I.%I', v_schema, v_tbl), 'id');
        IF v_seq IS NOT NULL THEN
            EXECUTE pg_catalog.format('GRANT USAGE, SELECT ON SEQUENCE %s TO %I', v_seq, v_role);
        END IF;
    END LOOP;

    -- Enforce invoking tenant role's RLS policies and table grants through CRM views.
    FOREACH v_tbl IN ARRAY ARRAY['record_details', 'plan_details', 'delivery_history']
    LOOP
        EXECUTE pg_catalog.format('ALTER VIEW %I.%I SET (security_invoker = true)', v_schema, v_tbl);
        EXECUTE pg_catalog.format('GRANT SELECT ON %I.%I TO %I', v_schema, v_tbl, v_role);
    END LOOP;

    -- Guarantee no grants on auth, organization, or simulated-provider tables.
    EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.owner_sign_ins FROM %I', v_schema, v_role);
    EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.simulated_messages FROM %I', v_schema, v_role);
    IF pg_catalog.to_regclass(pg_catalog.format('%I.organizations', v_schema)) IS NOT NULL THEN
        EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.organizations FROM %I', v_schema, v_role);
    END IF;
END
$$;
