-- Additive only. Interoperable MCP OAuth 2.1 authorization server tables.
-- Stores registered public clients, single-use session-bound consent challenges,
-- revocable actor grants, single-use S256 PKCE authorization codes, and opaque
-- SHA-256 hashed expiring access and rotating refresh tokens.
-- Tenant-scoped CRM transactions never receive grants on these tables.

CREATE TABLE oauth_clients (
    client_id text PRIMARY KEY
        CHECK (length(client_id) BETWEEN 1 AND 128 AND btrim(client_id) = client_id),
    client_name text NOT NULL
        CHECK (length(btrim(client_name)) BETWEEN 1 AND 120),
    registration_kind text NOT NULL
        CHECK (registration_kind IN ('static', 'dynamic')),
    redirect_uris text[] NOT NULL
        CHECK (cardinality(redirect_uris) BETWEEN 1 AND 8),
    grant_types text[] NOT NULL
        CHECK (
            cardinality(grant_types) BETWEEN 1 AND 2
            AND grant_types <@ ARRAY['authorization_code', 'refresh_token']::text[]
            AND 'authorization_code' = ANY(grant_types)
        ),
    response_types text[] NOT NULL
        CHECK (response_types = ARRAY['code']::text[]),
    scope text NOT NULL
        CHECK (scope IN ('mcp:read', 'mcp:write', 'mcp:read mcp:write')),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX oauth_clients_dynamic_recent
    ON oauth_clients(created_at DESC)
    WHERE registration_kind = 'dynamic';

-- Approved static public clients for Claude and Codex / ChatGPT hosted callbacks.
-- Local CLI clients (Codex CLI, Claude Code) register exact loopback callback URIs
-- via RFC 7591 dynamic client registration.
INSERT INTO oauth_clients(
    client_id,
    client_name,
    registration_kind,
    redirect_uris,
    grant_types,
    response_types,
    scope
)
VALUES
    (
        'claude',
        'Claude',
        'static',
        ARRAY[
            'https://claude.ai/api/mcp/auth_callback',
            'https://claude.com/api/mcp/auth_callback'
        ],
        ARRAY['authorization_code', 'refresh_token'],
        ARRAY['code'],
        'mcp:read mcp:write'
    ),
    (
        'codex',
        'Codex / ChatGPT',
        'static',
        ARRAY[
            'https://chatgpt.com/connector_platform_oauth_redirect',
            'https://platform.openai.com/apps-manage/oauth'
        ],
        ARRAY['authorization_code', 'refresh_token'],
        ARRAY['code'],
        'mcp:read mcp:write'
    )
ON CONFLICT (client_id) DO NOTHING;

CREATE TABLE oauth_consent_requests (
    csrf_hash bytea PRIMARY KEY CHECK (octet_length(csrf_hash) = 32),
    session_hash bytea NOT NULL CHECK (octet_length(session_hash) = 32),
    owner_workspace_id uuid NOT NULL,
    owner_actor_id uuid NOT NULL,
    client_id text NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    redirect_uri text NOT NULL CHECK (length(redirect_uri) BETWEEN 1 AND 512),
    requested_scope text NOT NULL
        CHECK (requested_scope IN ('mcp:read', 'mcp:write', 'mcp:read mcp:write')),
    audience text NOT NULL CHECK (audience LIKE 'https://%/mcp' AND length(audience) <= 300),
    code_challenge text NOT NULL CHECK (length(code_challenge) = 43),
    state text CHECK (state IS NULL OR length(state) BETWEEN 1 AND 512),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    CHECK (expires_at > created_at),
    FOREIGN KEY (owner_workspace_id, owner_actor_id)
        REFERENCES actors(workspace_id, id) ON DELETE CASCADE
);

CREATE INDEX oauth_consent_requests_expires ON oauth_consent_requests(expires_at);

CREATE TABLE oauth_grants (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    client_id text NOT NULL REFERENCES oauth_clients(client_id) ON DELETE RESTRICT,
    workspace_id uuid NOT NULL,
    actor_id uuid NOT NULL,
    actor_key_hash bytea NOT NULL,
    granted_by_actor_id uuid NOT NULL,
    scope text NOT NULL
        CHECK (scope IN ('mcp:read', 'mcp:write', 'mcp:read mcp:write')),
    audience text NOT NULL CHECK (audience LIKE 'https://%/mcp' AND length(audience) <= 300),
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz,
    CHECK (actor_id <> granted_by_actor_id),
    FOREIGN KEY (workspace_id, actor_id)
        REFERENCES actors(workspace_id, id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, granted_by_actor_id)
        REFERENCES actors(workspace_id, id) ON DELETE CASCADE
);

CREATE INDEX oauth_grants_workspace_active
    ON oauth_grants(workspace_id, created_at DESC)
    WHERE revoked_at IS NULL;

CREATE INDEX oauth_grants_actor_active
    ON oauth_grants(workspace_id, actor_id)
    WHERE revoked_at IS NULL;

CREATE TABLE oauth_auth_codes (
    code_hash bytea PRIMARY KEY CHECK (octet_length(code_hash) = 32),
    client_id text NOT NULL REFERENCES oauth_clients(client_id) ON DELETE RESTRICT,
    workspace_id uuid NOT NULL,
    actor_id uuid NOT NULL,
    actor_key_hash bytea NOT NULL,
    granted_by_actor_id uuid NOT NULL,
    redirect_uri text NOT NULL CHECK (length(redirect_uri) BETWEEN 1 AND 512),
    scope text NOT NULL
        CHECK (scope IN ('mcp:read', 'mcp:write', 'mcp:read mcp:write')),
    audience text NOT NULL CHECK (audience LIKE 'https://%/mcp' AND length(audience) <= 300),
    code_challenge text NOT NULL CHECK (length(code_challenge) = 43),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    used_at timestamptz,
    grant_id uuid REFERENCES oauth_grants(id) ON DELETE CASCADE,
    CHECK (expires_at > created_at),
    CHECK (actor_id <> granted_by_actor_id),
    CHECK (grant_id IS NULL OR used_at IS NOT NULL),
    FOREIGN KEY (workspace_id, actor_id)
        REFERENCES actors(workspace_id, id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, granted_by_actor_id)
        REFERENCES actors(workspace_id, id) ON DELETE CASCADE
);

CREATE INDEX oauth_auth_codes_expires ON oauth_auth_codes(expires_at);

CREATE TABLE oauth_access_tokens (
    token_hash bytea PRIMARY KEY CHECK (octet_length(token_hash) = 32),
    grant_id uuid NOT NULL REFERENCES oauth_grants(id) ON DELETE CASCADE,
    scope text NOT NULL
        CHECK (scope IN ('mcp:read', 'mcp:write', 'mcp:read mcp:write')),
    audience text NOT NULL CHECK (audience LIKE 'https://%/mcp' AND length(audience) <= 300),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    revoked_at timestamptz,
    CHECK (expires_at > created_at)
);

CREATE INDEX oauth_access_tokens_grant_active
    ON oauth_access_tokens(grant_id)
    WHERE revoked_at IS NULL;

CREATE INDEX oauth_access_tokens_expires ON oauth_access_tokens(expires_at);

CREATE TABLE oauth_refresh_tokens (
    token_hash bytea PRIMARY KEY CHECK (octet_length(token_hash) = 32),
    grant_id uuid NOT NULL REFERENCES oauth_grants(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    rotated_at timestamptz,
    replaced_by_hash bytea CHECK (replaced_by_hash IS NULL OR octet_length(replaced_by_hash) = 32),
    revoked_at timestamptz,
    CHECK (expires_at > created_at),
    CHECK (replaced_by_hash IS NULL OR rotated_at IS NOT NULL)
);

CREATE INDEX oauth_refresh_tokens_grant_active
    ON oauth_refresh_tokens(grant_id)
    WHERE revoked_at IS NULL AND rotated_at IS NULL;

CREATE INDEX oauth_refresh_tokens_expires ON oauth_refresh_tokens(expires_at);

-- Defense in depth: guarantee the tenant RLS role has no access to OAuth tables.
DO $$
DECLARE
    v_schema text := pg_catalog.current_schema();
    v_role text;
    v_tbl text;
BEGIN
    IF pg_catalog.to_regprocedure(pg_catalog.format('%I.comet_tenant_role()', v_schema)) IS NOT NULL THEN
        EXECUTE pg_catalog.format('SELECT %I.comet_tenant_role()', v_schema) INTO v_role;
        IF v_role IS NOT NULL AND EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = v_role) THEN
            FOREACH v_tbl IN ARRAY ARRAY[
                'oauth_clients',
                'oauth_consent_requests',
                'oauth_grants',
                'oauth_auth_codes',
                'oauth_access_tokens',
                'oauth_refresh_tokens'
            ]
            LOOP
                EXECUTE pg_catalog.format('REVOKE ALL ON TABLE %I.%I FROM %I', v_schema, v_tbl, v_role);
            END LOOP;
        END IF;
    END IF;
END
$$;
