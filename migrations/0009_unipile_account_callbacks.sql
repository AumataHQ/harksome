-- Additive only. Migration 0006 is reserved for RED1-674 and 0008 for RED1-677.
-- Stores durable deduplication and sanitized audit metadata for authenticated Unipile
-- account-status webhooks and Hosted Auth notify callbacks without altering earlier tables
-- or persisting raw callback bodies, secrets, or Hosted Auth state tokens.

CREATE TABLE unipile_account_callbacks (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    callback_kind text NOT NULL CHECK (callback_kind IN ('account_status', 'hosted_auth')),
    dedup_key text NOT NULL CHECK (length(dedup_key) BETWEEN 1 AND 256),
    provider_event_id text,
    provider_account_id text,
    workspace_id uuid REFERENCES workspaces,
    sender_id uuid,
    unipile_account_id uuid,
    session_id uuid,
    provider_status text NOT NULL DEFAULT '',
    normalized_status text,
    outcome text NOT NULL CHECK (
        outcome IN (
            'processed',
            'unmatched',
            'ignored',
            'stale',
            'failed',
            'mismatched_channel'
        )
    ),
    occurred_at timestamptz,
    received_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (callback_kind, dedup_key),
    CHECK ((workspace_id IS NULL) = (sender_id IS NULL)),
    CHECK (unipile_account_id IS NULL OR workspace_id IS NOT NULL),
    CHECK (session_id IS NULL OR workspace_id IS NOT NULL),
    FOREIGN KEY (workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id),
    FOREIGN KEY (workspace_id, unipile_account_id) REFERENCES unipile_accounts(workspace_id, id),
    FOREIGN KEY (workspace_id, session_id) REFERENCES unipile_connect_sessions(workspace_id, id)
);

CREATE INDEX unipile_account_callbacks_account_recent
    ON unipile_account_callbacks(provider_account_id, occurred_at DESC, received_at DESC)
    WHERE provider_account_id IS NOT NULL AND outcome = 'processed';

CREATE INDEX unipile_account_callbacks_workspace_recent
    ON unipile_account_callbacks(workspace_id, received_at DESC, id)
    WHERE workspace_id IS NOT NULL;
