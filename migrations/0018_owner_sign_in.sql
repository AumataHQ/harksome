-- A request becomes at most one browser session. Keep spent rows through
-- the request-rate window, including after sign-out.
CREATE TABLE owner_sign_ins (
    link_hash bytea PRIMARY KEY,
    workspace_id uuid NOT NULL,
    actor_id uuid NOT NULL,
    binding bytea NOT NULL,
    actor_key_hash bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    redeemed_at timestamptz,
    session_hash bytea UNIQUE,
    FOREIGN KEY (workspace_id, actor_id) REFERENCES actors(workspace_id, id) ON DELETE CASCADE,
    CHECK (session_hash IS NULL OR redeemed_at IS NOT NULL)
);
CREATE INDEX owner_sign_ins_recent ON owner_sign_ins(actor_id, created_at DESC);
