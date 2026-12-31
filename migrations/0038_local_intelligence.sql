-- Self-hosted provider calls. Only request counts and opt-ins are stored here.
-- Keys belong to the operator and never pass through a tenant or a browser.
CREATE TABLE local_controls (
 workspace_id uuid PRIMARY KEY REFERENCES workspaces ON DELETE CASCADE,
 ai_enabled boolean NOT NULL DEFAULT false, enrichment_enabled boolean NOT NULL DEFAULT false,
 ai_agents boolean NOT NULL DEFAULT false, enrichment_agents boolean NOT NULL DEFAULT false,
 monthly_limit integer NOT NULL DEFAULT 0 CHECK (monthly_limit BETWEEN 0 AND 10000),
 keywords text[] NOT NULL DEFAULT '{}'
);
CREATE TABLE local_jobs (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), workspace_id uuid NOT NULL REFERENCES workspaces ON DELETE CASCADE,
 actor_id uuid NOT NULL, contact_id uuid, contact_version bigint,
 action text NOT NULL CHECK (action IN ('analyze','draft','strategy','campaign','newsletter','enrich','research','watch')),
 objective text NOT NULL DEFAULT '', include_linkedin boolean NOT NULL DEFAULT false,
 status text NOT NULL DEFAULT 'queued' CHECK(status IN ('queued','running','done','failed','cancelled')),
 answer text NOT NULL DEFAULT '', reason text NOT NULL DEFAULT '',
 created_at timestamptz NOT NULL DEFAULT now(), started_at timestamptz, finished_at timestamptz,
 remaining integer NOT NULL DEFAULT 0 CHECK (remaining BETWEEN 0 AND 29),
 repeat_days integer NOT NULL DEFAULT 0 CHECK (repeat_days IN (0,1,7)), next_at timestamptz,
 input_tokens bigint NOT NULL DEFAULT 0, output_tokens bigint NOT NULL DEFAULT 0,
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id) ON DELETE SET NULL (contact_id)
);
CREATE INDEX local_queue ON local_jobs(created_at) WHERE status='queued';
CREATE INDEX local_due ON local_jobs(next_at) WHERE next_at IS NOT NULL;
CREATE INDEX local_usage ON local_jobs(workspace_id,created_at DESC);
CREATE INDEX local_attempts ON local_jobs(workspace_id,started_at) WHERE started_at IS NOT NULL;
CREATE TABLE local_profiles (
 workspace_id uuid NOT NULL, contact_id uuid NOT NULL, profile jsonb NOT NULL DEFAULT '{}',
 updated_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY(workspace_id,contact_id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id) ON DELETE CASCADE
);
CREATE TABLE local_signals (
 workspace_id uuid NOT NULL, id bigint GENERATED ALWAYS AS IDENTITY,
 contact_id uuid NOT NULL, kind text NOT NULL, summary text NOT NULL, url text NOT NULL DEFAULT '',
 baseline boolean NOT NULL DEFAULT false, created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,id),
 FOREIGN KEY(workspace_id,contact_id) REFERENCES contacts(workspace_id,id) ON DELETE CASCADE
);
CREATE INDEX local_contact_signals ON local_signals(workspace_id,contact_id,id DESC);

-- A scoped tenant can check the authority of a linked agent without seeing
-- membership or identities from another workspace.
CREATE VIEW local_authority WITH (security_barrier=true) AS
SELECT a.workspace_id,a.id,a.human
FROM actors a JOIN workspaces w ON w.id=a.workspace_id
LEFT JOIN organizations o ON o.id=w.organization_id
LEFT JOIN agency_agent_links l ON l.target_actor_id=a.id
WHERE w.id=comet_current_workspace_id() AND a.enabled
 AND (o.id IS NULL OR o.status='active' OR (o.status='trialing' AND o.trial_ends_at>now()))
 AND NOT EXISTS(SELECT 1 FROM system_actors x WHERE x.actor_id=a.id)
 AND ((a.human AND (w.organization_id IS NULL OR EXISTS(
    SELECT 1 FROM workspace_members m WHERE m.workspace_id=w.id AND m.actor_id=a.id AND m.role='owner')))
    OR (NOT a.human AND a.can_write))
 AND (l.id IS NULL OR (
   l.revoked_at IS NULL AND l.organization_id=w.organization_id AND l.target_workspace_id=w.id
   AND EXISTS(SELECT 1 FROM actors s JOIN workspaces sw ON sw.id=s.workspace_id
     WHERE s.id=l.source_actor_id AND s.workspace_id=l.source_workspace_id AND s.enabled
     AND NOT s.human AND s.can_write AND sw.organization_id=l.organization_id)
   AND (SELECT count(DISTINCT m.workspace_id) FROM workspace_members m JOIN actors h ON h.id=m.actor_id
     WHERE m.workspace_id IN (w.id,l.source_workspace_id) AND m.role='owner'
       AND lower(m.email)=lower(l.owner_email) AND h.enabled AND h.human)=2
 ));
DO $$ DECLARE tab text; r text:=comet_tenant_role(); BEGIN
 FOREACH tab IN ARRAY ARRAY['local_controls','local_jobs','local_profiles','local_signals'] LOOP
   EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY',tab);
   EXECUTE format('CREATE POLICY local_scope ON %I TO %I USING (workspace_id=comet_current_workspace_id()) WITH CHECK (workspace_id=comet_current_workspace_id())',tab,r);
   EXECUTE format('GRANT SELECT, INSERT, UPDATE ON %I TO %I',tab,r);
 END LOOP;
 EXECUTE format('GRANT SELECT ON local_authority TO %I',r);
 EXECUTE format('GRANT USAGE ON SEQUENCE local_signals_id_seq TO %I',r);
END $$;

-- Keep usage counters when personal records are removed. Old permissions and
-- recurring requests must not revive on a later opt-in or transfer.
CREATE FUNCTION local_revoke() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE w uuid; person uuid; author uuid;
BEGIN
 IF TG_TABLE_NAME='workspaces' THEN
   w:=OLD.id;
   UPDATE local_controls SET ai_enabled=false,enrichment_enabled=false,ai_agents=false,
     enrichment_agents=false,monthly_limit=0 WHERE workspace_id=w;
 ELSIF TG_TABLE_NAME='contacts' THEN
   w:=OLD.workspace_id; person:=OLD.id;
   IF TG_OP='DELETE' THEN
     UPDATE local_jobs SET answer='',objective='' WHERE workspace_id=w AND contact_id=person;
   END IF;
 ELSIF TG_TABLE_NAME='workspace_members' THEN
   w:=OLD.workspace_id; author:=OLD.actor_id;
 ELSE
   w:=OLD.workspace_id; author:=OLD.id;
 END IF;
 UPDATE local_jobs SET remaining=0,next_at=NULL,
   status=CASE WHEN status IN ('queued','running') THEN 'cancelled' ELSE status END,
   finished_at=coalesce(finished_at,now()),reason='Contact or access changed'
 WHERE workspace_id=w AND (person IS NULL OR contact_id=person)
   AND (author IS NULL OR actor_id=author) AND (status IN ('queued','running') OR remaining>0);
 RETURN OLD;
END $$;
CREATE TRIGGER local_transfer AFTER UPDATE OF organization_id ON workspaces
 FOR EACH ROW WHEN (NEW.organization_id IS DISTINCT FROM OLD.organization_id) EXECUTE FUNCTION local_revoke();
CREATE TRIGGER local_disable AFTER UPDATE OF enabled,can_write ON actors
 FOR EACH ROW WHEN (NOT NEW.enabled OR (OLD.can_write AND NOT NEW.can_write)) EXECUTE FUNCTION local_revoke();
CREATE TRIGGER local_demote AFTER DELETE OR UPDATE OF role ON workspace_members
 FOR EACH ROW WHEN (OLD.role='owner') EXECUTE FUNCTION local_revoke();
CREATE TRIGGER local_suppress AFTER UPDATE OF suppressed ON contacts
 FOR EACH ROW WHEN (NEW.suppressed) EXECUTE FUNCTION local_revoke();
CREATE TRIGGER local_forget BEFORE DELETE ON contacts FOR EACH ROW EXECUTE FUNCTION local_revoke();
