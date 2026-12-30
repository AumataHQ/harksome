-- Additive only. actions stays the single delivery history for one-off messages, editions and campaign touches.
-- Every reference below carries workspace_id, so a row cannot point into another workspace.
CREATE TABLE sender_accounts (
 workspace_id uuid NOT NULL REFERENCES workspaces, id uuid NOT NULL DEFAULT gen_random_uuid(),
 name text NOT NULL, channel text NOT NULL CHECK(channel IN ('email','linkedin','whatsapp','sms')),
 address text NOT NULL, provider text NOT NULL DEFAULT 'simulation' CHECK(provider IN ('simulation','unipile')),
 -- The name of a server-side secret, never the secret.
 credential_ref text CHECK(credential_ref ~ '^env:[A-Z][A-Z0-9_]{0,99}$'),
 enabled boolean NOT NULL DEFAULT true, version bigint NOT NULL DEFAULT 1, updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,id), UNIQUE(workspace_id,id,channel), UNIQUE(workspace_id,channel,address),
 -- Real outreach is off. Enabling a live provider needs a later, deliberate migration.
 CONSTRAINT live_providers_disabled CHECK(provider='simulation' OR NOT enabled)
);
-- contacts.email remains the email endpoint. Other channels live here.
CREATE TABLE contact_addresses (
 workspace_id uuid NOT NULL, contact_id uuid NOT NULL,
 channel text NOT NULL CHECK(channel IN ('linkedin','whatsapp','sms')), address text NOT NULL,
 updated_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,contact_id,channel),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id)
);
CREATE TABLE audiences (
 workspace_id uuid NOT NULL REFERENCES workspaces, id uuid NOT NULL DEFAULT gen_random_uuid(),
 name text NOT NULL, version bigint NOT NULL DEFAULT 1, updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,id)
);
-- Removal clears active instead of deleting, because plans keep pointing at their membership.
CREATE TABLE audience_members (
 workspace_id uuid NOT NULL, audience_id uuid NOT NULL, contact_id uuid NOT NULL,
 active boolean NOT NULL DEFAULT true, PRIMARY KEY(workspace_id,audience_id,contact_id),
 FOREIGN KEY(workspace_id,audience_id) REFERENCES audiences(workspace_id,id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id)
);
CREATE TABLE campaigns (
 workspace_id uuid NOT NULL REFERENCES workspaces, id uuid NOT NULL DEFAULT gen_random_uuid(),
 audience_id uuid NOT NULL, name text NOT NULL, brief text NOT NULL DEFAULT '',
 status text NOT NULL DEFAULT 'draft' CHECK(status IN ('draft','active','paused','completed','cancelled')),
 version bigint NOT NULL DEFAULT 1, updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,id), UNIQUE(workspace_id,id,audience_id),
 FOREIGN KEY(workspace_id,audience_id) REFERENCES audiences(workspace_id,id)
);
-- One independent plan per contact in a campaign.
CREATE TABLE outreach_plans (
 workspace_id uuid NOT NULL, id uuid NOT NULL DEFAULT gen_random_uuid(),
 campaign_id uuid NOT NULL, audience_id uuid NOT NULL, contact_id uuid NOT NULL,
 -- Whoever last changed what is sent. Delivery authority follows this actor.
 actor_id uuid NOT NULL, contact_version bigint NOT NULL,
 -- A worker, not a person, sets stopped and completed.
 status text NOT NULL DEFAULT 'active' CHECK(status IN ('active','paused','stopped','completed','cancelled')),
 -- Touches are due at an instant. The window bounds local sending hours on ISO weekdays.
 time_zone text NOT NULL DEFAULT 'UTC', window_start time, window_end time,
 weekdays smallint[] NOT NULL DEFAULT '{1,2,3,4,5,6,7}'
  CHECK(cardinality(weekdays)>0 AND weekdays <@ '{1,2,3,4,5,6,7}'::smallint[]),
 -- A reply, an opt-out or suppression always stops later touches. Plans can only add conditions.
 stop_on text[] NOT NULL DEFAULT '{reply,opt_out,suppressed}' CHECK(stop_on @> '{reply,opt_out,suppressed}'
  AND stop_on <@ '{reply,opt_out,suppressed,bounce,meeting}'),
 stop_at timestamptz,
 version bigint NOT NULL DEFAULT 1, content_version bigint NOT NULL DEFAULT 1,
 updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,id), UNIQUE(workspace_id,campaign_id,contact_id), UNIQUE(workspace_id,id,contact_id),
 CHECK(content_version<=version),
 CHECK((window_start IS NULL)=(window_end IS NULL) AND (window_start IS NULL OR window_start<window_end)),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,campaign_id,audience_id) REFERENCES campaigns(workspace_id,id,audience_id),
 FOREIGN KEY(workspace_id,audience_id,contact_id) REFERENCES audience_members(workspace_id,audience_id,contact_id)
);
CREATE INDEX plans_contact ON outreach_plans(workspace_id,contact_id);
CREATE TABLE plan_touches (
 workspace_id uuid NOT NULL, id uuid NOT NULL DEFAULT gen_random_uuid(),
 plan_id uuid NOT NULL, contact_id uuid NOT NULL,
 channel text NOT NULL, sender_id uuid NOT NULL, recipient text NOT NULL,
 subject text NOT NULL DEFAULT '', body text NOT NULL, due_at timestamptz NOT NULL,
 PRIMARY KEY(workspace_id,id), UNIQUE(workspace_id,id,plan_id,contact_id),
 CHECK(channel<>'email' OR subject<>''),
 FOREIGN KEY(workspace_id,plan_id,contact_id) REFERENCES outreach_plans(workspace_id,id,contact_id),
 FOREIGN KEY(workspace_id,sender_id,channel) REFERENCES sender_accounts(workspace_id,id,channel)
);
CREATE INDEX touches_plan ON plan_touches(workspace_id,plan_id,due_at);
CREATE INDEX touches_sender ON plan_touches(workspace_id,sender_id);

-- Each save appends the full state and the actor who saved it.
CREATE TABLE sender_versions (
 workspace_id uuid NOT NULL, id uuid NOT NULL, version bigint NOT NULL, actor_id uuid NOT NULL,
 snapshot jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,id,version),
 FOREIGN KEY(workspace_id,id) REFERENCES sender_accounts(workspace_id,id),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
CREATE TABLE audience_versions (
 workspace_id uuid NOT NULL, id uuid NOT NULL, version bigint NOT NULL, actor_id uuid NOT NULL,
 snapshot jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,id,version),
 FOREIGN KEY(workspace_id,id) REFERENCES audiences(workspace_id,id),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
CREATE TABLE campaign_versions (
 workspace_id uuid NOT NULL, id uuid NOT NULL, version bigint NOT NULL, actor_id uuid NOT NULL,
 snapshot jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,id,version),
 FOREIGN KEY(workspace_id,id) REFERENCES campaigns(workspace_id,id),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
CREATE TABLE plan_versions (
 workspace_id uuid NOT NULL, id uuid NOT NULL, version bigint NOT NULL, actor_id uuid NOT NULL,
 snapshot jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,id,version),
 FOREIGN KEY(workspace_id,id) REFERENCES outreach_plans(workspace_id,id),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
CREATE FUNCTION refuse_history_change() RETURNS trigger LANGUAGE plpgsql AS
 $$ BEGIN RAISE EXCEPTION 'Version history is append-only'; END $$;
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON sender_versions FOR EACH ROW EXECUTE FUNCTION refuse_history_change();
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON audience_versions FOR EACH ROW EXECUTE FUNCTION refuse_history_change();
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON campaign_versions FOR EACH ROW EXECUTE FUNCTION refuse_history_change();
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON plan_versions FOR EACH ROW EXECUTE FUNCTION refuse_history_change();

-- A decision covers one exact plan version. The newest decision is the one that counts.
CREATE TABLE plan_decisions (
 workspace_id uuid NOT NULL, id bigint GENERATED ALWAYS AS IDENTITY,
 plan_id uuid NOT NULL, plan_version bigint NOT NULL, actor_id uuid NOT NULL, approved boolean NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(), invalidated_at timestamptz, invalidated_reason text,
 PRIMARY KEY(workspace_id,id), CHECK((invalidated_at IS NULL)=(invalidated_reason IS NULL)),
 FOREIGN KEY(workspace_id,plan_id,plan_version) REFERENCES plan_versions(workspace_id,id,version),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
CREATE INDEX decisions_latest ON plan_decisions(workspace_id,plan_id,id DESC);

-- Existing rows were all simulated email, which the defaults state. No row is copied, so none can be lost or counted twice.
ALTER TABLE actions ADD COLUMN channel text NOT NULL DEFAULT 'email' CHECK(channel IN ('email','linkedin','whatsapp','sms')),
 ADD COLUMN sender_id uuid, ADD COLUMN plan_id uuid, ADD COLUMN plan_version bigint, ADD COLUMN touch_id uuid,
 ADD FOREIGN KEY(workspace_id,sender_id,channel) REFERENCES sender_accounts(workspace_id,id,channel),
 ADD FOREIGN KEY(workspace_id,plan_id,plan_version) REFERENCES plan_versions(workspace_id,id,version),
 ADD FOREIGN KEY(workspace_id,touch_id,plan_id,contact_id) REFERENCES plan_touches(workspace_id,id,plan_id,contact_id),
 -- Touches are approved with their plan, so the per-message approval path never sees one.
 ADD CONSTRAINT campaign_delivery CHECK(num_nonnulls(plan_id,plan_version,touch_id,sender_id)=0
  OR (num_nonnulls(plan_id,plan_version,touch_id,sender_id)=4 AND edition_id IS NULL AND status<>'pending'));
CREATE UNIQUE INDEX one_action_per_touch ON actions(workspace_id,touch_id) WHERE touch_id IS NOT NULL;

CREATE VIEW delivery_history AS
 SELECT m.workspace_id,m.id,CASE WHEN m.touch_id IS NOT NULL THEN 'campaign' WHEN m.edition_id IS NOT NULL THEN 'edition' ELSE 'one_off' END AS source,
  m.contact_id,m.actor_id,m.channel,m.sender_id,m.recipient,m.subject,m.body,m.status,m.created_at,m.decided_at,
  m.edition_id,p.campaign_id,m.plan_id,m.plan_version,m.touch_id
 FROM actions m LEFT JOIN outreach_plans p ON p.workspace_id=m.workspace_id AND p.id=m.plan_id;

-- The only definition of whether a plan is approved. It is computed from live rows, so a contact, audience, sender or
-- authority change voids an approval even if the writer knows nothing about plans.
CREATE VIEW plan_details AS
 SELECT p.*,CASE
   WHEN d.id IS NULL OR (NOT d.approved AND d.plan_version<p.content_version) THEN 'pending'
   WHEN NOT d.approved THEN 'rejected'
   WHEN d.invalidated_at IS NULL AND d.plan_version>=p.content_version AND c.version=p.contact_version
    AND NOT c.suppressed AND s.active AND a.enabled AND (a.human OR a.send_mode<>'deny')
    AND EXISTS(SELECT 1 FROM plan_touches t WHERE t.workspace_id=p.workspace_id AND t.plan_id=p.id)
    AND NOT EXISTS(SELECT 1 FROM plan_touches t JOIN sender_accounts x ON x.workspace_id=t.workspace_id AND x.id=t.sender_id
     WHERE t.workspace_id=p.workspace_id AND t.plan_id=p.id AND NOT x.enabled
      AND NOT EXISTS(SELECT 1 FROM actions m WHERE m.workspace_id=t.workspace_id AND m.touch_id=t.id))
   THEN 'approved' ELSE 'invalidated' END AS approval
 FROM outreach_plans p JOIN contacts c ON c.workspace_id=p.workspace_id AND c.id=p.contact_id
 JOIN audience_members s ON s.workspace_id=p.workspace_id AND s.audience_id=p.audience_id AND s.contact_id=p.contact_id
 JOIN actors a ON a.workspace_id=p.workspace_id AND a.id=p.actor_id
 LEFT JOIN LATERAL (SELECT * FROM plan_decisions x WHERE x.workspace_id=p.workspace_id AND x.plan_id=p.id ORDER BY x.id DESC LIMIT 1) d ON true;
