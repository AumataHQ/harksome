-- Additive only. Opt-in standing grants extend a bounded campaign grant across multiple
-- campaigns targeting the exact same frozen audience version (membership, contact version and
-- recipient) when the grantee agent holds autonomous mode. Existing grants default to 'campaign'
-- scope, still require an anchor campaign_id, and ordinary owner approvals stay intact.

ALTER TABLE campaign_grants
 ADD COLUMN scope text NOT NULL DEFAULT 'campaign'
  CHECK (scope IN ('campaign', 'standing'));

CREATE INDEX grants_scope ON campaign_grants(workspace_id, agent_id, scope, id);

-- Permanently invalidate grant-backed approvals whenever an agent loses the authority required
-- for that grant's scope (campaign grants require enabled + can_write + send_mode='allow' +
-- autonomy_mode IN ('campaign','autonomous'); standing grants additionally require
-- autonomy_mode='autonomous'). Restoring authority later can never revive stale rows, and
-- downgrading autonomous -> campaign preserves active campaign-grant approvals while voiding
-- standing-grant approvals. Ordinary owner approvals (grant_id IS NULL) stay intact.
CREATE OR REPLACE FUNCTION invalidate_grant_decisions_on_actor_change() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
 old_campaign_ok boolean := OLD.enabled AND OLD.can_write AND OLD.send_mode = 'allow'
  AND coalesce(OLD.autonomy_mode, 'review') IN ('campaign', 'autonomous');
 new_campaign_ok boolean := NEW.enabled AND NEW.can_write AND NEW.send_mode = 'allow'
  AND coalesce(NEW.autonomy_mode, 'review') IN ('campaign', 'autonomous');
 old_standing_ok boolean := OLD.enabled AND OLD.can_write AND OLD.send_mode = 'allow'
  AND coalesce(OLD.autonomy_mode, 'review') = 'autonomous';
 new_standing_ok boolean := NEW.enabled AND NEW.can_write AND NEW.send_mode = 'allow'
  AND coalesce(NEW.autonomy_mode, 'review') = 'autonomous';
 invalidate_campaign boolean := NOT old_campaign_ok OR NOT new_campaign_ok;
 invalidate_standing boolean := NOT old_standing_ok OR NOT new_standing_ok;
BEGIN
 IF invalidate_campaign OR invalidate_standing THEN
  WITH voided AS (
   UPDATE plan_decisions d
   SET invalidated_at = now(), invalidated_reason = 'agent autonomous permission revoked'
   FROM outreach_plans p, campaign_grants g
   WHERE d.workspace_id = NEW.workspace_id
     AND d.grant_id IS NOT NULL
     AND d.approved
     AND d.invalidated_at IS NULL
     AND d.id = (
      SELECT x.id FROM plan_decisions x
      WHERE x.workspace_id = d.workspace_id AND x.plan_id = d.plan_id
      ORDER BY x.id DESC LIMIT 1
     )
     AND p.workspace_id = d.workspace_id
     AND p.id = d.plan_id
     AND p.actor_id = NEW.id
     AND g.workspace_id = d.workspace_id
     AND g.id = d.grant_id
     AND (
      (g.scope = 'campaign' AND invalidate_campaign)
      OR (g.scope = 'standing' AND invalidate_standing)
     )
   RETURNING d.plan_id, d.plan_version, p.contact_id, d.grant_id
  )
  INSERT INTO events(workspace_id, actor_id, kind, contact_id, detail)
  SELECT NEW.workspace_id, NEW.id, 'plan.approval_invalidated', contact_id,
         jsonb_build_object('id', plan_id, 'version', plan_version, 'grant_id', grant_id, 'reason', 'agent autonomous permission revoked')
  FROM voided;
 END IF;
 RETURN NEW;
END
$$;

DROP TRIGGER IF EXISTS actors_grant_invalidation ON actors;
CREATE TRIGGER actors_grant_invalidation
 AFTER UPDATE OF enabled, can_write, send_mode, autonomy_mode ON actors
 FOR EACH ROW EXECUTE FUNCTION invalidate_grant_decisions_on_actor_change();

-- Preserve exact column order and types of plan_details (columns 1..19).
-- Ordinary owner approvals (d.grant_id IS NULL) follow unchanged rules.
-- Campaign grants require active allow-mode agent in campaign or autonomous mode and exact
-- campaign + frozen audience match. Standing grants require autonomous mode and exact frozen
-- audience match across campaigns, plus valid owner grant approval. Live Unipile LinkedIn
-- senders remain excluded from grant-backed approval.
CREATE OR REPLACE VIEW plan_details AS
 SELECT
  p.workspace_id, p.id, p.campaign_id, p.audience_id, p.contact_id, p.actor_id, p.contact_version,
  p.status, p.time_zone, p.window_start, p.window_end, p.weekdays, p.stop_on, p.stop_at,
  p.version, p.content_version, p.updated_at,
  CASE
   WHEN d.id IS NULL OR (NOT d.approved AND d.plan_version < p.content_version) THEN 'pending'
   WHEN NOT d.approved THEN 'rejected'
   WHEN d.invalidated_at IS NULL
    AND d.plan_version >= p.content_version
    AND c.version = p.contact_version
    AND NOT c.suppressed
    AND s.active
    AND a.enabled
    AND EXISTS(SELECT 1 FROM plan_touches t WHERE t.workspace_id = p.workspace_id AND t.plan_id = p.id)
    AND NOT EXISTS(
     SELECT 1 FROM plan_touches t
     JOIN sender_accounts x ON x.workspace_id = t.workspace_id AND x.id = t.sender_id
     WHERE t.workspace_id = p.workspace_id AND t.plan_id = p.id AND NOT x.enabled
      AND NOT EXISTS(SELECT 1 FROM actions m WHERE m.workspace_id = t.workspace_id AND m.touch_id = t.id)
    )
    AND (
     (d.grant_id IS NULL AND (a.human OR a.send_mode <> 'deny'))
     OR (
      d.grant_id IS NOT NULL
      AND NOT a.human
      AND a.can_write AND a.send_mode = 'allow'
      AND g.id IS NOT NULL
      AND g.revoked_at IS NULL
      AND EXISTS(
       SELECT 1 FROM actors granter
       WHERE granter.workspace_id = g.workspace_id
         AND granter.id = g.granted_by
         AND granter.human
         AND granter.enabled
      )
      AND NOT EXISTS(
       SELECT 1 FROM sender_accounts gs
       WHERE gs.workspace_id = g.workspace_id
         AND gs.id = g.sender_id
         AND gs.provider = 'unipile'
         AND gs.channel = 'linkedin'
      )
      AND (
       (g.scope = 'campaign' AND coalesce(a.autonomy_mode, 'review') IN ('campaign', 'autonomous') AND g.campaign_id = p.campaign_id)
       OR (g.scope = 'standing' AND coalesce(a.autonomy_mode, 'review') = 'autonomous')
      )
      AND g.agent_id = p.actor_id
      AND g.audience_id = p.audience_id
      AND g.expires_at > now()
      AND (g.outreach_cutoff_at IS NULL OR g.outreach_cutoff_at > now())
      AND gr.contact_id IS NOT NULL
      AND gr.revoked_at IS NULL
      AND gr.contact_version = p.contact_version
      AND gr.recipient = CASE
       WHEN g.channel = 'email' THEN c.email
       ELSE (
        SELECT ca.address FROM contact_addresses ca
        WHERE ca.workspace_id = p.workspace_id
          AND ca.contact_id = p.contact_id
          AND ca.channel = g.channel
       )
      END
      AND NOT EXISTS(
       SELECT 1 FROM audience_versions av
       WHERE av.workspace_id = g.workspace_id
         AND av.id = g.audience_id
         AND av.version > g.audience_version
         AND NOT coalesce(av.snapshot->'contact_ids' @> to_jsonb(p.contact_id::text), false)
      )
      AND (
       SELECT count(*) FROM plan_touches t
       WHERE t.workspace_id = p.workspace_id AND t.plan_id = p.id
      ) <= g.max_touches
      AND NOT EXISTS(
       SELECT 1 FROM plan_touches t
       WHERE t.workspace_id = p.workspace_id
         AND t.plan_id = p.id
         AND NOT EXISTS(SELECT 1 FROM actions m WHERE m.workspace_id = t.workspace_id AND m.touch_id = t.id)
         AND (
          t.sender_id <> g.sender_id
          OR t.channel <> g.channel
          OR t.recipient <> gr.recipient
          OR t.due_at > g.expires_at
          OR (g.outreach_cutoff_at IS NOT NULL AND t.due_at > g.outreach_cutoff_at)
         )
      )
     )
    )
   THEN 'approved'
   ELSE 'invalidated'
  END AS approval,
  CASE WHEN d.approved AND d.plan_version >= p.content_version THEN d.grant_id END AS grant_id
 FROM outreach_plans p
 JOIN contacts c ON c.workspace_id = p.workspace_id AND c.id = p.contact_id
 JOIN audience_members s ON s.workspace_id = p.workspace_id AND s.audience_id = p.audience_id AND s.contact_id = p.contact_id
 JOIN actors a ON a.workspace_id = p.workspace_id AND a.id = p.actor_id
 LEFT JOIN LATERAL (
  SELECT * FROM plan_decisions x
  WHERE x.workspace_id = p.workspace_id AND x.plan_id = p.id
  ORDER BY x.id DESC LIMIT 1
 ) d ON true
 LEFT JOIN campaign_grants g
  ON g.workspace_id = d.workspace_id AND g.id = d.grant_id
 LEFT JOIN campaign_grant_recipients gr
  ON gr.workspace_id = g.workspace_id
 AND gr.grant_id = g.id
 AND gr.grant_version = g.version
 AND gr.contact_id = p.contact_id;
