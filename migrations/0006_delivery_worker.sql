-- Additive. The previous release ignores the new tables and treats any touch with an actions row as already sent, so it
-- never edits or removes a message this release is sending.
-- dispatching: handed over, outcome not known yet. simulated_accepted: the simulated provider took it. simulated: the
-- simulated provider confirmed it. failed: known not to have arrived. unknown: parked for a person, never sent again by itself.
-- Real outcomes get their own names when a live provider exists, so a simulated row can never read as a real delivery.
ALTER TABLE actions DROP CONSTRAINT actions_status_check,
 ADD CONSTRAINT actions_status_check CHECK(status IN
  ('pending','simulated','rejected','cancelled','dispatching','simulated_accepted','failed','unknown')),
 ADD CONSTRAINT worker_status CHECK(touch_id IS NOT NULL OR status IN ('pending','simulated','rejected','cancelled')),
 ADD UNIQUE(workspace_id,id);
CREATE INDEX actions_sender ON actions(workspace_id,sender_id) WHERE sender_id IS NOT NULL;
-- Attempts in any 24 hours. An owner changes it with sender_save.
ALTER TABLE sender_accounts ADD COLUMN daily_limit integer NOT NULL DEFAULT 50 CHECK(daily_limit BETWEEN 0 AND 1000);
CREATE INDEX plans_live ON outreach_plans(workspace_id,id) WHERE status IN ('active','paused');

-- The worker's own identity in a workspace, so its events have an author. It is disabled and nobody holds its key.
CREATE TABLE system_actors (
 workspace_id uuid PRIMARY KEY, actor_id uuid NOT NULL,
 FOREIGN KEY(workspace_id,actor_id) REFERENCES actors(workspace_id,id)
);
-- One per campaign delivery, written in the transaction that claims the touch and before the provider is called.
-- The provider knows the message by its touch id, which never changes.
CREATE TABLE delivery_jobs (
 workspace_id uuid NOT NULL, action_id uuid NOT NULL,
 provider text NOT NULL DEFAULT 'simulation' CHECK(provider='simulation'),
 attempts integer NOT NULL DEFAULT 1, last_attempt_at timestamptz NOT NULL,
 -- Whoever holds the lease may record a result. When check_at passes, any worker can take it over and ask the provider.
 lease_id uuid, check_at timestamptz, checks integer NOT NULL DEFAULT 0,
 -- False once a person has to decide.
 resend boolean NOT NULL DEFAULT true,
 -- Set when an owner asked for another attempt.
 retry_at timestamptz,
 reason text, resolved_at timestamptz,
 PRIMARY KEY(workspace_id,action_id), FOREIGN KEY(workspace_id,action_id) REFERENCES actions(workspace_id,id)
);
CREATE INDEX jobs_due ON delivery_jobs(check_at) WHERE check_at IS NOT NULL;
-- Why a due touch has not been sent. Editing a plan replaces its unsent touches, which clears their rows here.
CREATE TABLE touch_holds (
 workspace_id uuid NOT NULL, touch_id uuid NOT NULL, reason text NOT NULL,
 since timestamptz NOT NULL, PRIMARY KEY(workspace_id,touch_id),
 FOREIGN KEY(workspace_id,touch_id) REFERENCES plan_touches(workspace_id,id) ON DELETE CASCADE
);
-- What the simulated provider remembers. It stands in for a system outside Comet, so nothing references it.
-- sent counts messages that would have reached a person. Anything above 1 is a double send.
CREATE TABLE simulated_messages (
 key uuid PRIMARY KEY, content bytea NOT NULL, mode text NOT NULL, calls integer NOT NULL, sent integer NOT NULL,
 state text NOT NULL CHECK(state IN ('lost','refused','accepted')), created_at timestamptz NOT NULL DEFAULT now()
);

-- The first instant from start on that is inside the sending hours on an allowed local day, or null if there is none in two
-- weeks. Hours are wall-clock hours in the zone, so an opening that a clock change skips moves on, and one it repeats counts twice.
CREATE FUNCTION next_open(start timestamptz, zone text, opens time, closes time, days smallint[]) RETURNS timestamptz
LANGUAGE sql STABLE AS $$
 SELECT min(x.at) FROM (
  SELECT start AS at UNION ALL
  SELECT ((start AT TIME ZONE zone)::date+n+coalesce(opens,'00:00')) AT TIME ZONE zone FROM generate_series(0,14) n
 ) x CROSS JOIN LATERAL (SELECT x.at AT TIME ZONE zone AS local) l
 WHERE x.at>=start AND extract(isodow FROM l.local)::smallint=ANY(days)
  AND (opens IS NULL OR (l.local::time>=opens AND l.local::time<closes))
$$;

-- New columns go last. Every row so far is a simulation, including those written before this table existed.
CREATE OR REPLACE VIEW delivery_history AS
 SELECT m.workspace_id,m.id,CASE WHEN m.touch_id IS NOT NULL THEN 'campaign' WHEN m.edition_id IS NOT NULL THEN 'edition' ELSE 'one_off' END AS source,
  m.contact_id,m.actor_id,m.channel,m.sender_id,m.recipient,m.subject,m.body,m.status,m.created_at,m.decided_at,
  m.edition_id,p.campaign_id,m.plan_id,m.plan_version,m.touch_id,
  coalesce(j.provider,'simulation') AS provider,j.attempts,j.last_attempt_at,j.check_at,j.reason,j.resolved_at
 FROM actions m LEFT JOIN outreach_plans p ON p.workspace_id=m.workspace_id AND p.id=m.plan_id
 LEFT JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id;
