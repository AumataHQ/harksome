-- Additive only. Explicit cross-workspace links for external agency agents.
-- Each active link maps one non-human, non-system source agent in a source workspace
-- to a newly issued, scoped target bot actor in a target workspace within the same organization.

CREATE TABLE agency_agent_links (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    organization_id uuid NOT NULL REFERENCES organizations(id),
    source_workspace_id uuid NOT NULL,
    source_actor_id uuid NOT NULL,
    target_workspace_id uuid NOT NULL,
    target_actor_id uuid NOT NULL UNIQUE,
    owner_email text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz,
    revoked_by_actor_id uuid,
    CHECK (source_workspace_id <> target_workspace_id),
    CHECK (source_actor_id <> target_actor_id),
    CHECK (owner_email = lower(owner_email) AND btrim(owner_email) <> ''),
    CHECK (revoked_by_actor_id IS NULL OR revoked_at IS NOT NULL),
    FOREIGN KEY (source_workspace_id, source_actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (target_workspace_id, target_actor_id) REFERENCES actors(workspace_id, id),
    FOREIGN KEY (revoked_by_actor_id) REFERENCES actors(id)
);

CREATE UNIQUE INDEX agency_agent_links_active_unique
    ON agency_agent_links(source_actor_id, target_workspace_id)
    WHERE revoked_at IS NULL;

CREATE INDEX agency_agent_links_source_active
    ON agency_agent_links(source_workspace_id, source_actor_id)
    WHERE revoked_at IS NULL;

CREATE INDEX agency_agent_links_target_active
    ON agency_agent_links(target_workspace_id, source_actor_id)
    WHERE revoked_at IS NULL;
