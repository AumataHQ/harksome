CREATE TABLE organizations (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
 name text NOT NULL CHECK (length(trim(name)) BETWEEN 1 AND 128),
 kind text NOT NULL CHECK(kind IN ('direct','agency')),
 owner_email text,
 plan text NOT NULL DEFAULT 'trial' CHECK(plan IN ('trial','starter','agency','internal')),
 status text NOT NULL DEFAULT 'trialing',
 trial_ends_at timestamptz DEFAULT now()+interval '14 days',
 created_at timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE workspaces
 ADD COLUMN organization_id uuid REFERENCES organizations,
 ADD COLUMN created_at timestamptz NOT NULL DEFAULT now(),
 ADD COLUMN brand jsonb NOT NULL DEFAULT '{}'::jsonb;
CREATE INDEX organization_workspaces ON workspaces(organization_id);
CREATE TABLE workspace_members(
 workspace_id uuid NOT NULL,
 actor_id uuid UNIQUE NOT NULL,
 email text NOT NULL CHECK(email=lower(email)),
 role text NOT NULL CHECK(role IN ('owner','admin','operator','approver','viewer')),
 created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,email),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id) ON DELETE CASCADE
);
CREATE INDEX member_lookup ON workspace_members(email);
CREATE TABLE tenant_audit(
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 organization_id uuid NOT NULL REFERENCES organizations,
 workspace_id uuid NOT NULL,
 actor_id uuid NOT NULL,
 action text NOT NULL,
 detail jsonb NOT NULL DEFAULT '{}',
 created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE enrollment_links(
 link_hash bytea PRIMARY KEY,
 email text NOT NULL,
 origin text NOT NULL,
 company text,
 kind text CHECK(kind IN ('agency','direct')),
 created_at timestamptz NOT NULL DEFAULT now(),
 used boolean NOT NULL DEFAULT false
);
CREATE INDEX enrollment_limit ON enrollment_links(email,created_at);
ALTER TABLE owner_sign_ins ADD COLUMN member_email text;
CREATE TABLE provision_requests(
 actor_id uuid NOT NULL REFERENCES actors,
 request_id uuid NOT NULL,
 workspace_id uuid NOT NULL REFERENCES workspaces,
 PRIMARY KEY(actor_id,request_id)
);
