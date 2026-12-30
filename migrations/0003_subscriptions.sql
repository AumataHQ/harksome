ALTER TABLE actors ADD COLUMN can_publish boolean NOT NULL DEFAULT false;
CREATE TABLE subscriptions (
 workspace_id uuid NOT NULL, contact_id uuid NOT NULL, topic text NOT NULL,
 subscribed boolean NOT NULL, evidence text NOT NULL, updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,contact_id,topic),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id)
);
CREATE INDEX subscriptions_audience ON subscriptions(workspace_id,topic,contact_id) WHERE subscribed;
CREATE TABLE editions (
 workspace_id uuid NOT NULL, id uuid NOT NULL DEFAULT gen_random_uuid(),
 actor_id uuid NOT NULL, topic text NOT NULL, subject text NOT NULL, body text NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,id),
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
ALTER TABLE actions ADD COLUMN edition_id uuid,
 ADD FOREIGN KEY(workspace_id,edition_id) REFERENCES editions(workspace_id,id);
CREATE UNIQUE INDEX one_action_per_recipient ON actions(workspace_id,edition_id,contact_id) WHERE edition_id IS NOT NULL;
