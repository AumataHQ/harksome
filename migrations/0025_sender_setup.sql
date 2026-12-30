-- Additive only. Self-service Resend sending domain onboarding per workspace.
-- Keeps domain setup strictly isolated from delivery switches and sender_accounts.
-- Local drafts (reserved = false) never hold a global cross-tenant domain reservation.

CREATE TABLE workspace_sender_domains (
    workspace_id uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    domain text NOT NULL CHECK (
        domain = lower(domain)
        AND length(domain) BETWEEN 3 AND 253
        AND position('@' IN domain) = 0
    ),
    from_address text NOT NULL CHECK (
        from_address = lower(from_address)
        AND length(from_address) BETWEEN 5 AND 320
        AND split_part(from_address, '@', 1) <> ''
        AND split_part(from_address, '@', 2) = domain
        AND split_part(from_address, '@', 3) = ''
    ),
    status text NOT NULL CHECK (
        status IN (
            'draft',
            'not_started',
            'pending',
            'verified',
            'partially_verified',
            'partially_failed',
            'failed',
            'temporary_failure'
        )
    ),
    provider_domain_id text CHECK (
        provider_domain_id IS NULL
        OR provider_domain_id ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
    ),
    records jsonb NOT NULL DEFAULT '[]'::jsonb CHECK (jsonb_typeof(records) = 'array'),
    reserved boolean NOT NULL DEFAULT false,
    updated_by uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    verified_at timestamptz,
    last_checked_at timestamptz,
    FOREIGN KEY (workspace_id, updated_by) REFERENCES actors(workspace_id, id),
    CHECK (reserved = (status <> 'draft')),
    CHECK (reserved = (provider_domain_id IS NOT NULL)),
    CHECK (
        status <> 'verified'
        OR (reserved AND provider_domain_id IS NOT NULL AND verified_at IS NOT NULL)
    )
);

-- Exact unique sending domain reservation across all tenants, active only once registered.
CREATE UNIQUE INDEX workspace_sender_domains_reserved_domain
    ON workspace_sender_domains(domain)
    WHERE reserved;

-- Prevent any two workspaces from referencing the same Resend domain object.
CREATE UNIQUE INDEX workspace_sender_domains_provider_id
    ON workspace_sender_domains(provider_domain_id)
    WHERE provider_domain_id IS NOT NULL;

-- Short-lived in-flight registration lock serializing concurrent domain registrations across
-- tenants without holding a database transaction open during provider HTTP calls.
CREATE TABLE sender_domain_claims (
    domain text PRIMARY KEY CHECK (
        domain = lower(domain)
        AND length(domain) BETWEEN 3 AND 253
        AND position('@' IN domain) = 0
    ),
    workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    claim_token uuid NOT NULL DEFAULT gen_random_uuid(),
    expires_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX sender_domain_claims_workspace ON sender_domain_claims(workspace_id);

CREATE INDEX sender_domain_claims_expires
    ON sender_domain_claims(expires_at);
