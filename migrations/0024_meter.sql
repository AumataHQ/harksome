-- Additive only. Daily per-workspace API call counters for organization usage metering.
CREATE TABLE IF NOT EXISTS workspace_api_usage (
    workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    day date NOT NULL DEFAULT (now() AT TIME ZONE 'UTC')::date,
    api_calls bigint NOT NULL DEFAULT 0 CHECK (api_calls >= 0),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, day)
);

CREATE INDEX IF NOT EXISTS workspace_api_usage_day
    ON workspace_api_usage(day, workspace_id);
