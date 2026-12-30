-- Additive migration enabling explicitly live-authorized Unipile V2 senders and distinct
-- live delivery statuses ('accepted', 'delivered') while preserving all V1 and simulation
-- invariants. Bare `UPDATE sender_accounts SET enabled = true` on a Unipile sender without
-- `live_authorized = true` continues to fail `live_providers_disabled`.

ALTER TABLE sender_accounts
 ADD COLUMN live_authorized boolean NOT NULL DEFAULT false,
 DROP CONSTRAINT live_providers_disabled,
 ADD CONSTRAINT live_providers_disabled CHECK (
  provider = 'simulation'
  OR NOT enabled
  OR (
   provider = 'unipile'
   AND live_authorized
   AND channel IN ('email', 'linkedin')
   AND credential_ref IS NOT NULL
   AND credential_ref ~ '^env:UNIPILE_[A-Z0-9][A-Z0-9_]{0,79}$'
   AND credential_ref !~ '_(API_KEY|DSN|WEBHOOK_SECRET|NOTIFY_URL)$'
  )
 ),
 ADD CONSTRAINT simulation_not_live_authorized CHECK (
  provider <> 'simulation' OR NOT live_authorized
 );

-- Distinct real-delivery statuses ('accepted' = provider accepted, 'delivered' = confirmed)
-- alongside existing simulation statuses. `worker_status` keeps one-off/edition rows
-- restricted to ('pending', 'simulated', 'rejected', 'cancelled').
ALTER TABLE actions
 DROP CONSTRAINT actions_status_check,
 ADD CONSTRAINT actions_status_check CHECK (
  status IN (
   'pending', 'simulated', 'rejected', 'cancelled',
   'dispatching', 'simulated_accepted', 'accepted', 'delivered', 'failed', 'unknown'
  )
 );

-- Allow live delivery jobs to record provider = 'unipile' alongside 'simulation'.
ALTER TABLE delivery_jobs
 DROP CONSTRAINT delivery_jobs_provider_check,
 ADD CONSTRAINT delivery_jobs_provider_check CHECK (provider IN ('simulation', 'unipile'));

-- Prevent live/simulation cross-contamination between delivery_jobs.provider, sender_accounts,
-- and actions.status. Existing loopback tests keep provider = 'simulation' on disabled
-- (enabled = false) Unipile senders; enabled live Unipile senders can never be simulated.
CREATE FUNCTION enforce_delivery_job_provider() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
 v_action_status text;
 v_sender_provider text;
 v_sender_enabled boolean;
 v_sender_live_authorized boolean;
BEGIN
 IF TG_OP = 'INSERT' OR NEW.provider IS DISTINCT FROM OLD.provider THEN
  SELECT a.status, s.provider, s.enabled, s.live_authorized
   INTO v_action_status, v_sender_provider, v_sender_enabled, v_sender_live_authorized
  FROM actions a
  LEFT JOIN sender_accounts s
   ON s.workspace_id = a.workspace_id AND s.id = a.sender_id
  WHERE a.workspace_id = NEW.workspace_id AND a.id = NEW.action_id;

  IF NEW.provider = 'unipile' THEN
   IF v_sender_provider IS DISTINCT FROM 'unipile'
    OR NOT coalesce(v_sender_enabled, false)
    OR NOT coalesce(v_sender_live_authorized, false)
   THEN
    RAISE EXCEPTION 'delivery_jobs provider=unipile requires an enabled live-authorized unipile sender'
     USING ERRCODE = '23514', CONSTRAINT = 'delivery_jobs_provider_check';
   END IF;
   IF v_action_status IN ('simulated', 'simulated_accepted') THEN
    RAISE EXCEPTION 'simulated actions cannot use delivery_jobs provider=unipile'
     USING ERRCODE = '23514', CONSTRAINT = 'delivery_jobs_provider_check';
   END IF;
  ELSIF NEW.provider = 'simulation' THEN
   IF v_action_status IN ('accepted', 'delivered') THEN
    RAISE EXCEPTION 'live delivery actions cannot use delivery_jobs provider=simulation'
     USING ERRCODE = '23514', CONSTRAINT = 'delivery_jobs_provider_check';
   END IF;
   IF v_sender_provider = 'unipile' AND coalesce(v_sender_enabled, false) THEN
    RAISE EXCEPTION 'enabled live unipile sender cannot use delivery_jobs provider=simulation'
     USING ERRCODE = '23514', CONSTRAINT = 'delivery_jobs_provider_check';
   END IF;
  END IF;
 END IF;
 RETURN NEW;
END
$$;

CREATE TRIGGER delivery_jobs_provider_consistency
 BEFORE INSERT OR UPDATE ON delivery_jobs
 FOR EACH ROW EXECUTE FUNCTION enforce_delivery_job_provider();

CREATE FUNCTION enforce_action_delivery_status() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 -- Non-touch actions (one-off and edition) are governed directly by the worker_status CHECK constraint.
 IF NEW.touch_id IS NULL THEN
  RETURN NEW;
 END IF;
 IF NEW.status IN ('accepted', 'delivered') THEN
  IF NOT EXISTS (
   SELECT 1 FROM delivery_jobs j
   WHERE j.workspace_id = NEW.workspace_id
     AND j.action_id = NEW.id
     AND j.provider = 'unipile'
  ) THEN
   RAISE EXCEPTION 'live delivery status % requires a delivery_jobs row with provider=unipile', NEW.status
    USING ERRCODE = '23514', CONSTRAINT = 'actions_status_check';
  END IF;
 ELSIF NEW.status IN ('simulated', 'simulated_accepted') THEN
  IF EXISTS (
   SELECT 1 FROM delivery_jobs j
   WHERE j.workspace_id = NEW.workspace_id
     AND j.action_id = NEW.id
     AND j.provider = 'unipile'
  ) THEN
   RAISE EXCEPTION 'live unipile delivery job cannot be marked %', NEW.status
    USING ERRCODE = '23514', CONSTRAINT = 'actions_status_check';
  END IF;
  IF NEW.sender_id IS NOT NULL AND EXISTS (
   SELECT 1 FROM sender_accounts s
   WHERE s.workspace_id = NEW.workspace_id
     AND s.id = NEW.sender_id
     AND s.provider = 'unipile'
     AND s.enabled
  ) THEN
   RAISE EXCEPTION 'enabled live unipile sender cannot be marked %', NEW.status
    USING ERRCODE = '23514', CONSTRAINT = 'actions_status_check';
  END IF;
 END IF;
 RETURN NEW;
END
$$;

CREATE TRIGGER actions_delivery_status_consistency
 BEFORE INSERT OR UPDATE OF status ON actions
 FOR EACH ROW EXECUTE FUNCTION enforce_action_delivery_status();

-- Keep exact column order/types while reporting accurate provider for live vs simulated rows.
CREATE OR REPLACE VIEW delivery_history AS
 SELECT m.workspace_id,m.id,CASE WHEN m.touch_id IS NOT NULL THEN 'campaign' WHEN m.edition_id IS NOT NULL THEN 'edition' ELSE 'one_off' END AS source,
  m.contact_id,m.actor_id,m.channel,m.sender_id,m.recipient,m.subject,m.body,m.status,m.created_at,m.decided_at,
  m.edition_id,p.campaign_id,m.plan_id,m.plan_version,m.touch_id,
  coalesce(j.provider, CASE WHEN m.status IN ('accepted','delivered') THEN 'unipile' ELSE 'simulation' END) AS provider,
  j.attempts,j.last_attempt_at,j.check_at,j.reason,j.resolved_at
 FROM actions m LEFT JOIN outreach_plans p ON p.workspace_id=m.workspace_id AND p.id=m.plan_id
 LEFT JOIN delivery_jobs j ON j.workspace_id=m.workspace_id AND j.action_id=m.id;
