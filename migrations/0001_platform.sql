CREATE TABLE workspaces (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), name text NOT NULL
);
CREATE TABLE actors (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), workspace_id uuid NOT NULL REFERENCES workspaces,
 name text NOT NULL, key_hash bytea UNIQUE NOT NULL, human boolean NOT NULL DEFAULT false,
 enabled boolean NOT NULL DEFAULT true, can_write boolean NOT NULL DEFAULT false,
 send_mode text NOT NULL DEFAULT 'deny' CHECK (send_mode IN ('deny','allow','review')),
 UNIQUE(workspace_id,id), UNIQUE(workspace_id,name)
);
CREATE TABLE contacts (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), workspace_id uuid NOT NULL REFERENCES workspaces,
 name text NOT NULL, email text NOT NULL, company text NOT NULL DEFAULT '', notes text NOT NULL DEFAULT '',
 version bigint NOT NULL DEFAULT 1, suppressed boolean NOT NULL DEFAULT false,
 updated_at timestamptz NOT NULL DEFAULT now(), UNIQUE(workspace_id,id), UNIQUE(workspace_id,email)
);
CREATE INDEX contacts_recent ON contacts(workspace_id,updated_at DESC,id);
CREATE TABLE goals (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), workspace_id uuid NOT NULL,
 actor_id uuid NOT NULL, title text NOT NULL, notes text NOT NULL DEFAULT '',
 status text NOT NULL DEFAULT 'active' CHECK(status IN ('active','paused','closed')),
 version bigint NOT NULL DEFAULT 1, updated_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
CREATE TABLE actions (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), workspace_id uuid NOT NULL,
 actor_id uuid NOT NULL, contact_id uuid NOT NULL, contact_version bigint NOT NULL,
 recipient text NOT NULL, subject text NOT NULL, body text NOT NULL,
 status text NOT NULL CHECK(status IN ('pending','simulated','rejected','cancelled')),
 created_at timestamptz NOT NULL DEFAULT now(), decided_at timestamptz,
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id)
);
CREATE INDEX actions_queue ON actions(workspace_id,status,created_at DESC);
CREATE INDEX actions_contact ON actions(workspace_id,contact_id,created_at DESC);
CREATE TABLE events (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, workspace_id uuid NOT NULL,
 actor_id uuid NOT NULL, contact_id uuid, kind text NOT NULL, detail jsonb NOT NULL,
 created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id)
);
CREATE INDEX events_cursor ON events(workspace_id,id);
CREATE INDEX events_contact ON events(workspace_id,contact_id,id DESC);
CREATE TABLE wakeups (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), workspace_id uuid NOT NULL,
 actor_id uuid NOT NULL, contact_id uuid, reason text NOT NULL, due_at timestamptz NOT NULL,
 completed_at timestamptz, lease_until timestamptz, lease_id uuid,
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id)
);
CREATE INDEX wakeups_due ON wakeups(workspace_id,actor_id,due_at) WHERE completed_at IS NULL;
CREATE TABLE commands (
 workspace_id uuid NOT NULL, actor_id uuid NOT NULL, request_key text NOT NULL,
 request_hash bytea NOT NULL, result jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id),
 PRIMARY KEY(workspace_id,actor_id,request_key)
);
