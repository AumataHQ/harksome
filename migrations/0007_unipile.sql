-- Additive only. Migration 0006 is reserved for the delivery worker (RED1-674).
-- Keeps sender_accounts.live_providers_disabled intact and leaves existing tables untouched.
-- Never stores raw API keys, provider passwords, cookies or hosted auth URLs.

-- Workspace-scoped mapping between Comet senders and connected Unipile accounts.
-- Also serves as the additive lookup contract for RED1-677 reply ingestion:
-- (workspace_id, sender_id) -> sender_accounts, provider_account_id UNIQUE, disconnected_at nullable.
CREATE TABLE unipile_accounts (
 workspace_id uuid NOT NULL,
 id uuid NOT NULL DEFAULT gen_random_uuid(),
 sender_id uuid NOT NULL,
 provider_account_id text NOT NULL UNIQUE CHECK(length(btrim(provider_account_id)) BETWEEN 1 AND 200),
 provider_type text NOT NULL DEFAULT 'unknown',
 status text NOT NULL DEFAULT 'ok' CHECK(status IN (
  'connecting','ok','credentials_required','stopped','restricted','disconnected','deleted'
 )),
 provider_status text NOT NULL DEFAULT '',
 capabilities jsonb NOT NULL DEFAULT '{}' CHECK(jsonb_typeof(capabilities) = 'object'),
 last_error_code text,
 last_error_detail text,
 connected_at timestamptz NOT NULL DEFAULT now(),
 reconnected_at timestamptz,
 last_synced_at timestamptz,
 disconnected_at timestamptz,
 updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, id),
 FOREIGN KEY(workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id)
);
CREATE UNIQUE INDEX unipile_accounts_active_sender
 ON unipile_accounts(workspace_id, sender_id)
 WHERE disconnected_at IS NULL;
CREATE INDEX unipile_accounts_sender
 ON unipile_accounts(workspace_id, sender_id, updated_at DESC);

-- Single-use server-side Hosted Auth connect/reconnect sessions.
-- Only the SHA-256 digest of the state token is stored.
CREATE TABLE unipile_connect_sessions (
 workspace_id uuid NOT NULL,
 id uuid NOT NULL DEFAULT gen_random_uuid(),
 sender_id uuid NOT NULL,
 actor_id uuid NOT NULL,
 flow_type text NOT NULL CHECK(flow_type IN ('create','reconnect')),
 state_hash bytea UNIQUE NOT NULL CHECK(octet_length(state_hash) = 32),
 target_provider_account_id text,
 expires_at timestamptz NOT NULL,
 completed_at timestamptz,
 cancelled_at timestamptz,
 provider_account_id text,
 created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, id),
 CHECK(completed_at IS NULL OR cancelled_at IS NULL),
 CHECK((flow_type = 'reconnect') = (target_provider_account_id IS NOT NULL)),
 FOREIGN KEY(workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id),
 FOREIGN KEY(workspace_id, actor_id) REFERENCES actors(workspace_id, id)
);
CREATE INDEX unipile_connect_sessions_sender
 ON unipile_connect_sessions(workspace_id, sender_id, created_at DESC);

-- Ensure actions exposes a composite (workspace_id, id) unique target for tenant-safe foreign keys,
-- without duplicating if migration 0006 already added one.
DO $$
BEGIN
 IF NOT EXISTS (
  SELECT 1 FROM pg_constraint c
  JOIN pg_class t ON t.oid = c.conrelid
  JOIN pg_namespace n ON n.oid = t.relnamespace
  WHERE n.nspname = current_schema() AND t.relname = 'actions' AND c.contype IN ('u', 'p')
   AND pg_get_constraintdef(c.oid) = 'UNIQUE (workspace_id, id)'
 ) THEN
  ALTER TABLE actions ADD CONSTRAINT actions_workspace_id_unique UNIQUE (workspace_id, id);
 END IF;
END $$;

-- Outbound Unipile delivery ledger keyed by stable workspace-scoped correlation_id.
-- Persists provider outbound IDs, rate-limit backoff windows and uncertain states to prevent blind resends.
CREATE TABLE unipile_deliveries (
 workspace_id uuid NOT NULL,
 id uuid NOT NULL DEFAULT gen_random_uuid(),
 correlation_id text NOT NULL CHECK(length(correlation_id) BETWEEN 1 AND 128),
 sender_id uuid NOT NULL,
 unipile_account_id uuid,
 provider_account_id text NOT NULL,
 action_id uuid,
 channel text NOT NULL CHECK(channel IN ('email','linkedin')),
 operation text NOT NULL CHECK(operation IN (
  'email_send','email_newsletter_recipient','linkedin_message','linkedin_inmail'
 )),
 recipient text NOT NULL,
 recipient_provider_id text,
 subject text NOT NULL DEFAULT '',
 body_sha256 bytea NOT NULL CHECK(octet_length(body_sha256) = 32),
 status text NOT NULL CHECK(status IN (
  'in_flight','sent','throttled','disconnected','transient_failure','permanent_failure','uncertain'
 )),
 attempt_count integer NOT NULL DEFAULT 1 CHECK(attempt_count >= 1),
 provider_message_id text,
 provider_chat_id text,
 provider_tracking_id text,
 provider_immutable_id text,
 provider_request_id text,
 http_status smallint,
 error_code text,
 error_detail text,
 retry_after_at timestamptz,
 reconciled_at timestamptz,
 created_at timestamptz NOT NULL DEFAULT now(),
 updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, id),
 UNIQUE(workspace_id, correlation_id),
 CHECK(status <> 'sent' OR num_nonnulls(provider_message_id, provider_chat_id, provider_tracking_id, provider_immutable_id) >= 1),
 FOREIGN KEY(workspace_id, sender_id) REFERENCES sender_accounts(workspace_id, id),
 FOREIGN KEY(workspace_id, unipile_account_id) REFERENCES unipile_accounts(workspace_id, id),
 FOREIGN KEY(workspace_id, action_id) REFERENCES actions(workspace_id, id)
);
CREATE INDEX unipile_deliveries_action
 ON unipile_deliveries(workspace_id, action_id)
 WHERE action_id IS NOT NULL;
CREATE INDEX unipile_deliveries_status
 ON unipile_deliveries(workspace_id, status, updated_at DESC);
CREATE INDEX unipile_deliveries_sender
 ON unipile_deliveries(workspace_id, sender_id, created_at DESC);
