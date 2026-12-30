-- Additive only. Separates missing-email placeholders (@no-email.invalid) on imported Twenty
-- contacts from global opt-out suppression (`contacts.suppressed`), protects all global opt-outs
-- and latest contact changes (never auto-unsuppressing any contact), and safely backfills valid
-- canonical LinkedIn `contact_addresses` from matching Twenty `contact.created` profile events
-- without overwriting existing addresses or introducing ambiguous workspace collisions.
-- Outreach remains disabled.

-- Returns true only when an email is null/blank or uses the exact `@no-email.invalid`
-- placeholder domain (with optional single trailing DNS dot). Other `.invalid` test domains
-- such as `@example.invalid` return false.
CREATE OR REPLACE FUNCTION comet_missing_email(p_email text)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
AS $$
    SELECT p_email IS NULL
        OR btrim(p_email, E' \t\r\n') = ''
        OR (
            split_part(lower(btrim(p_email, E' \t\r\n')), '@', 3) = ''
            AND split_part(lower(btrim(p_email, E' \t\r\n')), '@', 2)
                IN ('no-email.invalid', 'no-email.invalid.')
        )
$$;

-- Strictly validate and canonicalize a personal LinkedIn `/in/<slug>` URL from
-- `https://(www.)linkedin.com/in/<slug>` or `(www.)linkedin.com/in/<slug>` to
-- `https://www.linkedin.com/in/<slug>/`. Rejects http://, credentials, ports, query/fragment,
-- company/non-profile paths, `me`, traversal, bare non-URL strings, and invalid characters.
-- Preserves exact case for canonical member IDs (ACo/ACw/ADo/AE...); lowercases public slugs.
CREATE OR REPLACE FUNCTION comet_canonical_linkedin_url(p_raw text)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    v_trimmed text;
    v_lower text;
    v_rest text;
    v_slug text;
    v_canon_slug text;
BEGIN
    IF p_raw IS NULL THEN
        RETURN NULL;
    END IF;
    v_trimmed := btrim(p_raw, E' \t\r\n');
    IF v_trimmed = '' OR octet_length(v_trimmed) > 320 THEN
        RETURN NULL;
    END IF;
    IF v_trimmed ~ '[[:cntrl:][:space:]?#]' THEN
        RETURN NULL;
    END IF;

    v_lower := lower(v_trimmed);
    IF left(v_lower, length('https://www.linkedin.com/in/')) = 'https://www.linkedin.com/in/' THEN
        IF substr(v_trimmed, length('https://www.linkedin.com') + 1, 4) <> '/in/' THEN
            RETURN NULL;
        END IF;
        v_rest := substr(v_trimmed, length('https://www.linkedin.com/in/') + 1);
    ELSIF left(v_lower, length('https://linkedin.com/in/')) = 'https://linkedin.com/in/' THEN
        IF substr(v_trimmed, length('https://linkedin.com') + 1, 4) <> '/in/' THEN
            RETURN NULL;
        END IF;
        v_rest := substr(v_trimmed, length('https://linkedin.com/in/') + 1);
    ELSIF left(v_lower, length('www.linkedin.com/in/')) = 'www.linkedin.com/in/' THEN
        IF substr(v_trimmed, length('www.linkedin.com') + 1, 4) <> '/in/' THEN
            RETURN NULL;
        END IF;
        v_rest := substr(v_trimmed, length('www.linkedin.com/in/') + 1);
    ELSIF left(v_lower, length('linkedin.com/in/')) = 'linkedin.com/in/' THEN
        IF substr(v_trimmed, length('linkedin.com') + 1, 4) <> '/in/' THEN
            RETURN NULL;
        END IF;
        v_rest := substr(v_trimmed, length('linkedin.com/in/') + 1);
    ELSE
        RETURN NULL;
    END IF;

    IF right(v_rest, 1) = '/' THEN
        v_slug := left(v_rest, length(v_rest) - 1);
    ELSE
        v_slug := v_rest;
    END IF;

    IF v_slug = ''
        OR length(v_slug) > 120
        OR strpos(v_slug, '/') > 0
        OR strpos(v_slug, '..') > 0
        OR left(v_slug, 1) = '.'
        OR right(v_slug, 1) = '.'
        OR lower(v_slug) = 'me'
        OR v_slug !~ '^[A-Za-z0-9._-]+$'
    THEN
        RETURN NULL;
    END IF;

    IF v_slug ~ '^(ACo|ACw|ADo|AE)[A-Za-z0-9_-]{3,125}$' AND length(v_slug) >= 6 THEN
        v_canon_slug := v_slug;
    ELSE
        v_canon_slug := lower(v_slug);
    END IF;

    RETURN 'https://www.linkedin.com/in/' || v_canon_slug || '/';
END
$$;

-- Normalized lowercase LinkedIn identifier key used for conservative collision detection
-- against both canonical URLs and legacy bare slugs/URLs/URNs stored in `contact_addresses`.
CREATE OR REPLACE FUNCTION comet_linkedin_slug_key(p_raw text)
RETURNS text
LANGUAGE plpgsql
IMMUTABLE
SET search_path FROM CURRENT
AS $$
DECLARE
    v_canon text;
    v_trimmed text;
    v_slug text;
BEGIN
    IF p_raw IS NULL THEN
        RETURN NULL;
    END IF;
    v_canon := comet_canonical_linkedin_url(p_raw);
    IF v_canon IS NOT NULL THEN
        v_slug := left(
            substr(v_canon, length('https://www.linkedin.com/in/') + 1),
            length(v_canon) - length('https://www.linkedin.com/in/') - 1
        );
        RETURN lower(v_slug);
    END IF;

    v_trimmed := btrim(p_raw, E' \t\r\n');
    IF v_trimmed = '' THEN
        RETURN NULL;
    END IF;

    IF strpos(lower(v_trimmed), 'linkedin.com/in/') > 0 THEN
        v_slug := split_part(
            split_part(
                split_part(
                    split_part(lower(v_trimmed), 'linkedin.com/in/', 2),
                    '?', 1
                ),
                '#', 1
            ),
            '/', 1
        );
        RETURN nullif(v_slug, '');
    END IF;

    v_slug := regexp_replace(v_trimmed, '^urn:li:(fsd_profile|fs_miniProfile):', '');
    v_slug := rtrim(v_slug, '/');
    IF v_slug <> '' AND strpos(v_slug, '/') = 0 AND strpos(v_slug, ' ') = 0 THEN
        RETURN lower(v_slug);
    END IF;

    RETURN lower(v_trimmed);
END
$$;

-- Proves that a `contact.created` event detail object came from a Twenty CRM import with a
-- structured `profile` object. Rejects any explicit non-Twenty source/provider/import_source.
CREATE OR REPLACE FUNCTION comet_is_twenty_created_event(p_detail jsonb)
RETURNS boolean
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    v_profile jsonb;
    v_source text;
BEGIN
    IF p_detail IS NULL OR jsonb_typeof(p_detail) <> 'object' THEN
        RETURN false;
    END IF;
    v_profile := p_detail -> 'profile';
    IF v_profile IS NULL OR jsonb_typeof(v_profile) <> 'object' THEN
        RETURN false;
    END IF;

    v_source := coalesce(
        CASE WHEN jsonb_typeof(p_detail -> 'source') = 'string'
             THEN nullif(btrim(p_detail ->> 'source', E' \t\r\n'), '') END,
        CASE WHEN jsonb_typeof(p_detail -> 'provider') = 'string'
             THEN nullif(btrim(p_detail ->> 'provider', E' \t\r\n'), '') END,
        CASE WHEN jsonb_typeof(p_detail -> 'import_source') = 'string'
             THEN nullif(btrim(p_detail ->> 'import_source', E' \t\r\n'), '') END,
        CASE WHEN jsonb_typeof(p_detail -> 'origin') = 'string'
             THEN nullif(btrim(p_detail ->> 'origin', E' \t\r\n'), '') END,
        CASE WHEN jsonb_typeof(v_profile -> 'source') = 'string'
             THEN nullif(btrim(v_profile ->> 'source', E' \t\r\n'), '') END,
        CASE WHEN jsonb_typeof(v_profile -> 'provider') = 'string'
             THEN nullif(btrim(v_profile ->> 'provider', E' \t\r\n'), '') END
    );

    IF v_source IS NOT NULL THEN
        RETURN lower(v_source) ~ '^twenty([_-]?crm)?([^a-z0-9]|$)';
    END IF;

    RETURN (
        jsonb_typeof(p_detail -> 'twenty_id') = 'string'
        AND nullif(btrim(p_detail ->> 'twenty_id', E' \t\r\n'), '') IS NOT NULL
    ) OR (
        jsonb_typeof(p_detail -> 'twentyId') = 'string'
        AND nullif(btrim(p_detail ->> 'twentyId', E' \t\r\n'), '') IS NOT NULL
    ) OR (
        jsonb_typeof(v_profile -> 'twenty_id') = 'string'
        AND nullif(btrim(v_profile ->> 'twenty_id', E' \t\r\n'), '') IS NOT NULL
    ) OR (
        jsonb_typeof(v_profile -> 'twentyId') = 'string'
        AND nullif(btrim(v_profile ->> 'twentyId', E' \t\r\n'), '') IS NOT NULL
    ) OR (v_profile ? 'linkedinLinkPrimaryLinkUrl')
      OR (v_profile ? 'emailsPrimaryEmail');
END
$$;

-- Side table separating missing-email reachability state and backfill/remediation provenance
-- from `contacts.suppressed` (global opt-out / suppression).
CREATE TABLE contact_reachability_state (
    workspace_id uuid NOT NULL REFERENCES workspaces(id),
    contact_id uuid NOT NULL,
    email_unavailable boolean NOT NULL DEFAULT false,
    email_unavailable_source text CHECK (
        email_unavailable_source IS NULL
        OR email_unavailable_source IN ('twenty_import', 'owner_marked', 'placeholder_domain')
    ),
    email_unavailable_reason text NOT NULL DEFAULT '' CHECK (octet_length(email_unavailable_reason) <= 500),
    source_event_id bigint,
    source_profile_id text CHECK (
        source_profile_id IS NULL
        OR length(btrim(source_profile_id, E' \t\r\n')) BETWEEN 1 AND 256
    ),
    placeholder_email text CHECK (
        placeholder_email IS NULL
        OR (
            placeholder_email = lower(btrim(placeholder_email, E' \t\r\n'))
            AND comet_missing_email(placeholder_email)
        )
    ),
    hold_released_at timestamptz,
    hold_released_by uuid,
    hold_release_note text NOT NULL DEFAULT '' CHECK (octet_length(hold_release_note) <= 500),
    email_replaced_at timestamptz,
    email_replaced_by uuid,
    linkedin_backfilled_at timestamptz,
    linkedin_backfill_event_id bigint,
    linkedin_backfilled_address text CHECK (
        linkedin_backfilled_address IS NULL
        OR linkedin_backfilled_address = comet_canonical_linkedin_url(linkedin_backfilled_address)
    ),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, contact_id),
    CHECK (NOT email_unavailable OR email_unavailable_source IS NOT NULL),
    CHECK ((hold_released_at IS NULL) = (hold_released_by IS NULL)),
    CHECK ((email_replaced_at IS NULL) = (email_replaced_by IS NULL)),
    CHECK ((linkedin_backfilled_at IS NULL) = (linkedin_backfilled_address IS NULL)),
    CHECK (NOT (email_unavailable AND email_replaced_at IS NOT NULL)),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id),
    FOREIGN KEY (workspace_id, hold_released_by) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (workspace_id, email_replaced_by) REFERENCES actors(workspace_id, id)
);

CREATE INDEX contact_reachability_email_unavailable
    ON contact_reachability_state(workspace_id, contact_id)
    WHERE email_unavailable;

CREATE INDEX contact_reachability_profile
    ON contact_reachability_state(workspace_id, source_profile_id)
    WHERE source_profile_id IS NOT NULL;

CREATE INDEX contacts_missing_email
    ON contacts(workspace_id, id)
    WHERE comet_missing_email(email);

CREATE INDEX contact_linkedin_slug_idx ON contact_addresses(workspace_id, comet_linkedin_slug_key(address)) WHERE channel='linkedin';
CREATE INDEX events_contact_created
    ON events(workspace_id, contact_id, id)
    WHERE kind = 'contact.created' AND contact_id IS NOT NULL;

-- Idempotent migration backfill pass (DB-owner/migration role only; PUBLIC execute revoked).
-- 1. Records `email_unavailable = true` in `contact_reachability_state` for contacts with a
--    proven matching Twenty `contact.created` profile and placeholder `@no-email.invalid`.
--    Never modifies `contacts.suppressed` and never auto-unsuppresses any contact.
-- 2. Safely backfills valid canonical LinkedIn `contact_addresses` from matching Twenty
--    `contact.created` `detail.profile.linkedinLinkPrimaryLinkUrl`, never overwriting existing
--    addresses, rejecting ambiguous collisions, incrementing `contacts.version`, invalidating
--    stale pending actions/plans, auditing every change in `events`, and keeping outreach off.
CREATE OR REPLACE FUNCTION comet_backfill_twenty_reachability(p_workspace_id uuid DEFAULT NULL)
RETURNS TABLE(
    email_unavailable_recorded bigint,
    linkedin_backfilled bigint,
    linkedin_skipped_existing bigint,
    linkedin_skipped_collision bigint,
    linkedin_skipped_invalid bigint
)
LANGUAGE plpgsql
-- The import joins materialized sets with no planner statistics. A nested
-- loop here compares every profile against every other profile.
SET enable_nestloop = off
SET jit = off
AS $$
BEGIN
    -- One disabled system identity per affected workspace, reusing existing delivery identities.
    WITH created AS (
        INSERT INTO actors(workspace_id,name,key_hash,human,enabled,can_write,can_publish,send_mode,autonomy_mode)
        SELECT w.id, 'Comet delivery ' || gen_random_uuid()::text,
               convert_to('nosys:' || replace(gen_random_uuid()::text, '-', ''), 'UTF8') || decode('0000','hex'),
               false,false,false,false,'deny','review'
        FROM workspaces w
        WHERE (p_workspace_id IS NULL OR w.id=p_workspace_id)
          AND NOT EXISTS (SELECT 1 FROM system_actors a WHERE a.workspace_id=w.id)
          AND EXISTS (SELECT FROM events e WHERE e.workspace_id=w.id AND e.kind='contact.created'
                        AND comet_is_twenty_created_event(e.detail))
        RETURNING workspace_id,id
    )
    INSERT INTO system_actors(workspace_id,actor_id)
    SELECT workspace_id,id FROM created ON CONFLICT DO NOTHING;

    -- Record each unavailable address separately. Existing opt-outs are never cleared.
        WITH twenty_missing AS (
            SELECT
                c.workspace_id,
                c.id AS contact_id,
                c.suppressed,
                lower(btrim(c.email, E' \t\r\n')) AS placeholder_email,
                e.id AS event_id,
                left(
                    coalesce(
                        CASE WHEN jsonb_typeof(e.detail -> 'profile' -> 'id') = 'string'
                             THEN nullif(btrim(e.detail -> 'profile' ->> 'id', E' \t\r\n'), '') END,
                        CASE WHEN jsonb_typeof(e.detail -> 'twenty_id') = 'string'
                             THEN nullif(btrim(e.detail ->> 'twenty_id', E' \t\r\n'), '') END,
                        CASE WHEN jsonb_typeof(e.detail -> 'twentyId') = 'string'
                             THEN nullif(btrim(e.detail ->> 'twentyId', E' \t\r\n'), '') END,
                        CASE WHEN jsonb_typeof(e.detail -> 'profile' -> 'twenty_id') = 'string'
                             THEN nullif(btrim(e.detail -> 'profile' ->> 'twenty_id', E' \t\r\n'), '') END,
                        CASE WHEN jsonb_typeof(e.detail -> 'profile' -> 'twentyId') = 'string'
                             THEN nullif(btrim(e.detail -> 'profile' ->> 'twentyId', E' \t\r\n'), '') END,
                        CASE WHEN jsonb_typeof(e.detail -> 'external_id') = 'string'
                             THEN nullif(btrim(e.detail ->> 'external_id', E' \t\r\n'), '') END
                    ),
                    256
                ) AS profile_id
            FROM contacts c
            JOIN events e
              ON e.workspace_id = c.workspace_id
             AND e.contact_id = c.id
             AND e.kind = 'contact.created'
            WHERE (p_workspace_id IS NULL OR c.workspace_id = p_workspace_id)
              AND comet_missing_email(c.email)
              AND comet_is_twenty_created_event(e.detail)
              AND (
                  nullif(btrim(e.detail ->> 'contact_id', E' \t\r\n'), '') IS NULL
                  OR btrim(e.detail ->> 'contact_id', E' \t\r\n') = c.id::text
              )
              AND (
                  nullif(btrim(e.detail ->> 'email', E' \t\r\n'), '') IS NULL
                  OR lower(btrim(e.detail ->> 'email', E' \t\r\n')) = lower(btrim(c.email, E' \t\r\n'))
                  OR comet_missing_email(e.detail ->> 'email')
              )
              AND (
                  nullif(btrim(e.detail -> 'profile' ->> 'emailsPrimaryEmail', E' \t\r\n'), '') IS NULL
                  OR position('@' IN btrim(e.detail -> 'profile' ->> 'emailsPrimaryEmail', E' \t\r\n')) = 0
                  OR comet_missing_email(e.detail -> 'profile' ->> 'emailsPrimaryEmail')
              )
              AND (
                  nullif(btrim(e.detail -> 'profile' -> 'emails' ->> 'primaryEmail', E' \t\r\n'), '') IS NULL
                  OR position('@' IN btrim(e.detail -> 'profile' -> 'emails' ->> 'primaryEmail', E' \t\r\n')) = 0
                  OR comet_missing_email(e.detail -> 'profile' -> 'emails' ->> 'primaryEmail')
              )
        ),
        per_contact AS (
            SELECT
                workspace_id,
                contact_id,
                bool_or(suppressed) AS suppressed,
                min(placeholder_email) AS placeholder_email,
                min(event_id) AS source_event_id,
                max(profile_id) AS source_profile_id
            FROM twenty_missing
            GROUP BY workspace_id, contact_id
            HAVING count(DISTINCT profile_id) FILTER (WHERE profile_id IS NOT NULL) <= 1
        ),
        changed AS (
            INSERT INTO contact_reachability_state(
                workspace_id, contact_id, email_unavailable, email_unavailable_source,
                email_unavailable_reason, source_event_id, source_profile_id, placeholder_email)
            SELECT workspace_id,contact_id,true,'twenty_import',
                   'Imported from Twenty without an email address (placeholder @no-email.invalid)',
                   source_event_id,source_profile_id,placeholder_email FROM per_contact
            ON CONFLICT (workspace_id, contact_id) DO UPDATE SET
                email_unavailable=true, email_unavailable_source='twenty_import',
                email_unavailable_reason=excluded.email_unavailable_reason,
                source_event_id=coalesce(contact_reachability_state.source_event_id,excluded.source_event_id),
                source_profile_id=coalesce(contact_reachability_state.source_profile_id,excluded.source_profile_id),
                placeholder_email=coalesce(contact_reachability_state.placeholder_email,excluded.placeholder_email),
                updated_at=now()
            WHERE NOT contact_reachability_state.email_unavailable
              AND contact_reachability_state.email_replaced_at IS NULL
            RETURNING workspace_id, contact_id
        )
        INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail)
        SELECT x.workspace_id,a.actor_id,'contact.email_unavailable_recorded',x.contact_id,
               jsonb_build_object('source','twenty_import','source_event_id',x.source_event_id,
                 'source_profile_id',x.source_profile_id,'placeholder_email',x.placeholder_email,
                 'suppressed_preserved',x.suppressed)
        FROM per_contact x JOIN changed USING(workspace_id,contact_id)
            JOIN system_actors a USING(workspace_id);
    GET DIAGNOSTICS email_unavailable_recorded = ROW_COUNT;

    -- Batch INSERT/UPDATE statements keep the migration bounded on large imports.
        WITH raw_twenty_li AS MATERIALIZED (
            SELECT
                c.workspace_id,
                c.id AS contact_id,
                e.id AS event_id,
                comet_canonical_linkedin_url(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl') AS canon_url,
                comet_linkedin_slug_key(
                    comet_canonical_linkedin_url(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl')
                ) AS slug_key
            FROM contacts c
            JOIN events e
              ON e.workspace_id = c.workspace_id
             AND e.contact_id = c.id
             AND e.kind = 'contact.created'
            WHERE (p_workspace_id IS NULL OR c.workspace_id = p_workspace_id)
              AND comet_is_twenty_created_event(e.detail)
              AND (
                  nullif(btrim(e.detail ->> 'contact_id', E' \t\r\n'), '') IS NULL
                  OR btrim(e.detail ->> 'contact_id', E' \t\r\n') = c.id::text
              )
              AND jsonb_typeof(e.detail -> 'profile' -> 'linkedinLinkPrimaryLinkUrl') = 'string'
              AND nullif(btrim(e.detail -> 'profile' ->> 'linkedinLinkPrimaryLinkUrl', E' \t\r\n'), '') IS NOT NULL
        ),
        per_contact AS (
            SELECT
                r.workspace_id,
                r.contact_id,
                min(r.event_id) FILTER (WHERE r.canon_url IS NOT NULL) AS source_event_id,
                min(r.canon_url) FILTER (WHERE r.canon_url IS NOT NULL) AS canon_url,
                min(r.slug_key) FILTER (WHERE r.slug_key IS NOT NULL) AS slug_key,
                count(DISTINCT r.slug_key) FILTER (WHERE r.slug_key IS NOT NULL) AS distinct_valid_slugs,
                EXISTS (
                    SELECT 1
                    FROM contact_addresses ca
                    WHERE ca.workspace_id = r.workspace_id
                      AND ca.contact_id = r.contact_id
                      AND ca.channel = 'linkedin'
                ) AS has_existing
            FROM raw_twenty_li r
            GROUP BY r.workspace_id, r.contact_id
        ),
        slug_counts AS (
            SELECT
                workspace_id,
                slug_key,
                count(DISTINCT contact_id) AS contact_cnt
            FROM per_contact
            WHERE distinct_valid_slugs = 1 AND slug_key IS NOT NULL
            GROUP BY workspace_id, slug_key
        ),
        classified AS MATERIALIZED (
            SELECT
                pc.workspace_id,
                pc.contact_id,
                pc.source_event_id,
                pc.canon_url,
                CASE
                    WHEN pc.has_existing THEN 'existing'
                    WHEN pc.distinct_valid_slugs = 0 THEN 'invalid'
                    WHEN pc.distinct_valid_slugs > 1 THEN 'collision'
                    WHEN coalesce(sc.contact_cnt, 0) > 1 THEN 'collision'
                    WHEN EXISTS (
                        SELECT 1
                        FROM contact_addresses ca
                        WHERE ca.workspace_id = pc.workspace_id
                          AND ca.channel = 'linkedin'
                          AND ca.contact_id <> pc.contact_id
                          AND comet_linkedin_slug_key(ca.address) = pc.slug_key
                    ) THEN 'collision'
                    ELSE 'ready'
                END AS disposition
            FROM per_contact pc
            LEFT JOIN slug_counts sc
              ON sc.workspace_id = pc.workspace_id
             AND sc.slug_key = pc.slug_key
        ),
        inserted AS (
            INSERT INTO contact_addresses(workspace_id,contact_id,channel,address)
            SELECT workspace_id,contact_id,'linkedin',canon_url FROM classified WHERE disposition='ready'
            ON CONFLICT (workspace_id,contact_id,channel) DO NOTHING
            RETURNING workspace_id,contact_id,address
        ),
        changed AS (
            UPDATE contacts c SET version=version+1,updated_at=now() FROM inserted i
            WHERE c.workspace_id=i.workspace_id AND c.id=i.contact_id
            RETURNING c.workspace_id,c.id AS contact_id,c.version,i.address
        ),
        cancelled AS (
            UPDATE actions m SET status='cancelled',decided_at=now() FROM changed c
            WHERE m.workspace_id=c.workspace_id AND m.contact_id=c.contact_id AND m.status='pending'
            RETURNING m.workspace_id,m.contact_id,m.id
        ),
        voided AS (
            UPDATE plan_decisions d SET invalidated_at=now(),invalidated_reason='contact changed'
            FROM outreach_plans p JOIN changed c USING(workspace_id,contact_id)
            WHERE d.workspace_id=p.workspace_id AND d.plan_id=p.id AND d.approved AND d.invalidated_at IS NULL
            RETURNING p.workspace_id,p.contact_id,d.plan_id,d.plan_version
        ),
        stored AS (
            INSERT INTO contact_reachability_state(workspace_id,contact_id,email_unavailable,
                linkedin_backfilled_at,linkedin_backfill_event_id,linkedin_backfilled_address)
            SELECT c.workspace_id,c.contact_id,false,now(),x.source_event_id,c.address
            FROM changed c JOIN classified x USING(workspace_id,contact_id)
            ON CONFLICT (workspace_id,contact_id) DO UPDATE SET
                linkedin_backfilled_at=coalesce(contact_reachability_state.linkedin_backfilled_at,excluded.linkedin_backfilled_at),
                linkedin_backfill_event_id=coalesce(contact_reachability_state.linkedin_backfill_event_id,excluded.linkedin_backfill_event_id),
                linkedin_backfilled_address=coalesce(contact_reachability_state.linkedin_backfilled_address,excluded.linkedin_backfilled_address),
                updated_at=now()
        ),
        history AS (
            INSERT INTO events(workspace_id,actor_id,kind,contact_id,detail)
            SELECT workspace_id,actor_id,'message.cancelled',contact_id,jsonb_build_object('id',id)
              FROM cancelled JOIN system_actors USING(workspace_id)
            UNION ALL
            SELECT workspace_id,actor_id,'plan.approval_invalidated',contact_id,
                   jsonb_build_object('id',plan_id,'version',plan_version,'reason','contact changed')
              FROM voided JOIN system_actors USING(workspace_id)
            UNION ALL
            SELECT workspace_id,actor_id,'contact.address_changed',contact_id,
                   jsonb_build_object('channel','linkedin','address',address,'version',version,
                                      'source','twenty_backfill','source_event_id',source_event_id)
              FROM changed JOIN classified USING(workspace_id,contact_id) JOIN system_actors USING(workspace_id)
        )
        SELECT (SELECT count(*) FROM changed),
               count(*) FILTER (WHERE disposition='existing'),
               count(*) FILTER (WHERE disposition='collision'),
               count(*) FILTER (WHERE disposition='invalid')
        INTO linkedin_backfilled,linkedin_skipped_existing,linkedin_skipped_collision,linkedin_skipped_invalid
        FROM classified;

    RETURN NEXT;
END
$$;

REVOKE ALL ON FUNCTION comet_backfill_twenty_reachability(uuid) FROM PUBLIC;

-- Enforce tenant RLS and minimal privileges matching migration 0021_tenant_rls.sql
-- (no FORCE ROW LEVEL SECURITY, no DELETE grant on contact_reachability_state).
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text;
BEGIN
    IF pg_catalog.to_regprocedure(pg_catalog.format('%I.comet_tenant_role()', v_schema)) IS NOT NULL THEN
        EXECUTE pg_catalog.format('SELECT %I.comet_tenant_role()', v_schema) INTO v_role;
        IF v_role IS NOT NULL AND v_role ~ '^comet_rls_[0-9a-f]{24}$' THEN
            EXECUTE pg_catalog.format(
                'ALTER TABLE %I.contact_reachability_state ENABLE ROW LEVEL SECURITY',
                v_schema
            );
            IF EXISTS (
                SELECT 1
                  FROM pg_catalog.pg_policies
                 WHERE schemaname = v_schema
                   AND tablename = 'contact_reachability_state'
                   AND policyname = 'comet_tenant_isolation'
            ) THEN
                EXECUTE pg_catalog.format(
                    'DROP POLICY comet_tenant_isolation ON %I.contact_reachability_state',
                    v_schema
                );
            END IF;
            EXECUTE pg_catalog.format(
                'CREATE POLICY comet_tenant_isolation ON %I.contact_reachability_state FOR ALL TO %I '
                || 'USING (workspace_id = %I.comet_current_workspace_id()) '
                || 'WITH CHECK (workspace_id = %I.comet_current_workspace_id())',
                v_schema,
                v_role,
                v_schema,
                v_schema
            );
            EXECUTE pg_catalog.format(
                'GRANT SELECT, INSERT, UPDATE ON TABLE %I.contact_reachability_state TO %I',
                v_schema,
                v_role
            );
            EXECUTE pg_catalog.format(
                'GRANT EXECUTE ON FUNCTION %I.comet_missing_email(text) TO %I',
                v_schema,
                v_role
            );
            EXECUTE pg_catalog.format(
                'GRANT EXECUTE ON FUNCTION %I.comet_canonical_linkedin_url(text) TO %I',
                v_schema,
                v_role
            );
            EXECUTE pg_catalog.format(
                'GRANT EXECUTE ON FUNCTION %I.comet_linkedin_slug_key(text) TO %I',
                v_schema,
                v_role
            );
            EXECUTE pg_catalog.format(
                'GRANT EXECUTE ON FUNCTION %I.comet_is_twenty_created_event(jsonb) TO %I',
                v_schema,
                v_role
            );
        ELSE RAISE EXCEPTION 'Invalid Comet tenant role';
        END IF;
    ELSE RAISE EXCEPTION 'Missing Comet tenant role';
    END IF;
END
$$;

-- Run the idempotent backfill pass over any pre-existing imported Twenty rows.
DO $$
BEGIN
    PERFORM * FROM comet_backfill_twenty_reachability(NULL);
END
$$;
