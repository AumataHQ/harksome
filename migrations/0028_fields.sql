-- Additive only. Typed custom field definitions and values for contacts and records,
-- with workspace-scoped referential integrity, non-destructive archival, and PostgreSQL RLS.

CREATE TABLE custom_field_definitions (
    workspace_id uuid NOT NULL REFERENCES workspaces(id),
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    object_type text NOT NULL CHECK (object_type IN ('contact', 'record')),
    record_kind text CHECK (
        record_kind IS NULL
        OR record_kind IN ('company', 'deal', 'task', 'ticket', 'meeting')
    ),
    key text NOT NULL CHECK (key ~ '^[a-z][a-z0-9_]{0,63}$'),
    label text NOT NULL CHECK (btrim(label) <> '' AND length(label) <= 120),
    description text NOT NULL DEFAULT '' CHECK (length(description) <= 500),
    field_type text NOT NULL CHECK (
        field_type IN (
            'text',
            'number',
            'boolean',
            'date',
            'datetime',
            'select',
            'multi_select',
            'url',
            'email'
        )
    ),
    options text[] NOT NULL DEFAULT '{}'::text[],
    required boolean NOT NULL DEFAULT false,
    show_in_context boolean NOT NULL DEFAULT true,
    version bigint NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_by uuid NOT NULL,
    updated_by uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    archived_at timestamptz,
    archived_by uuid,
    PRIMARY KEY (workspace_id, id),
    UNIQUE (workspace_id, object_type, key),
    UNIQUE (workspace_id, id, object_type),
    CHECK (object_type = 'record' OR record_kind IS NULL),
    CHECK (
        CASE
            WHEN field_type IN ('select', 'multi_select') THEN
                coalesce(array_length(options, 1), 0) BETWEEN 1 AND 100
            ELSE
                coalesce(array_length(options, 1), 0) = 0
        END
    ),
    CHECK ((archived_at IS NULL) = (archived_by IS NULL)),
    FOREIGN KEY (workspace_id, created_by) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, updated_by) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, archived_by) REFERENCES actors(workspace_id, id)
);

CREATE INDEX custom_field_definitions_list
    ON custom_field_definitions(workspace_id, object_type, archived_at, id);

CREATE TABLE custom_field_values (
    workspace_id uuid NOT NULL,
    field_id uuid NOT NULL,
    object_type text NOT NULL CHECK (object_type IN ('contact', 'record')),
    object_id uuid NOT NULL,
    contact_id uuid,
    record_id uuid,
    value jsonb NOT NULL CHECK (value <> 'null'::jsonb),
    text_value text,
    number_value double precision,
    bool_value boolean,
    date_value date,
    timestamp_value timestamptz,
    options_value text[],
    updated_by uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, field_id, object_id),
    CHECK (
        (object_type = 'contact' AND contact_id = object_id AND record_id IS NULL)
        OR (object_type = 'record' AND record_id = object_id AND contact_id IS NULL)
    ),
    CHECK (
        number_value IS NULL
        OR (
            number_value <> 'NaN'::double precision
            AND number_value <> 'Infinity'::double precision
            AND number_value <> '-Infinity'::double precision
        )
    ),
    CHECK (
        num_nonnulls(
            text_value,
            number_value,
            bool_value,
            date_value,
            timestamp_value,
            options_value
        ) = 1
    ),
    FOREIGN KEY (workspace_id, field_id, object_type)
        REFERENCES custom_field_definitions(workspace_id, id, object_type),
    FOREIGN KEY (workspace_id, contact_id)
        REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, record_id)
        REFERENCES records(workspace_id, id),
    FOREIGN KEY (workspace_id, updated_by)
        REFERENCES actors(workspace_id, id)
);

CREATE INDEX custom_field_values_object
    ON custom_field_values(workspace_id, object_id, field_id);

CREATE INDEX custom_field_values_field_text
    ON custom_field_values(workspace_id, field_id, left(text_value, 128), object_id)
    WHERE text_value IS NOT NULL;

CREATE INDEX custom_field_values_field_number
    ON custom_field_values(workspace_id, field_id, number_value, object_id)
    WHERE number_value IS NOT NULL;

CREATE INDEX custom_field_values_field_bool
    ON custom_field_values(workspace_id, field_id, bool_value, object_id)
    WHERE bool_value IS NOT NULL;

CREATE INDEX custom_field_values_field_date
    ON custom_field_values(workspace_id, field_id, date_value, object_id)
    WHERE date_value IS NOT NULL;

CREATE INDEX custom_field_values_field_timestamp
    ON custom_field_values(workspace_id, field_id, timestamp_value, object_id)
    WHERE timestamp_value IS NOT NULL;

CREATE INDEX custom_field_values_field_options
    ON custom_field_values USING gin (options_value)
    WHERE options_value IS NOT NULL;

-- Tenant RLS policies and minimal per-table DML grants for the non-BYPASSRLS tenant role.
-- Matches 0021_tenant_rls.sql (ENABLE without FORCE so unscoped service queries keep working).
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text;
    v_entry record;
BEGIN
    EXECUTE pg_catalog.format('SELECT %I.comet_tenant_role()', v_schema) INTO v_role;

    FOR v_entry IN
        SELECT * FROM (VALUES
            ('custom_field_definitions', 'SELECT, INSERT, UPDATE'),
            ('custom_field_values',      'SELECT, INSERT, UPDATE, DELETE')
        ) AS t(tbl, privs)
    LOOP
        EXECUTE pg_catalog.format(
            'ALTER TABLE %I.%I ENABLE ROW LEVEL SECURITY',
            v_schema,
            v_entry.tbl
        );
        IF EXISTS (
            SELECT 1
              FROM pg_catalog.pg_policies
             WHERE schemaname = v_schema
               AND tablename = v_entry.tbl
               AND policyname = 'comet_tenant_isolation'
        ) THEN
            EXECUTE pg_catalog.format(
                'DROP POLICY comet_tenant_isolation ON %I.%I',
                v_schema,
                v_entry.tbl
            );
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
        EXECUTE pg_catalog.format(
            'GRANT %s ON TABLE %I.%I TO %I',
            v_entry.privs,
            v_schema,
            v_entry.tbl,
            v_role
        );
    END LOOP;
END
$$;
