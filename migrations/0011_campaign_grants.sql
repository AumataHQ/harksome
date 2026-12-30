-- Additive only. Bounded autonomous campaign grants let an owner authorize one agent for a
-- specific frozen audience version (membership, contact version and recipient), campaign, sender,
-- channel, expiry, optional outreach cutoff, daily new-contact limit, per-contact touch limit and
-- total touch budget. Ordinary owner plan approvals (plan_decisions.grant_id IS NULL) stay intact.

CREATE TABLE campaign_grants (
 workspace_id uuid NOT NULL REFERENCES workspaces,
 id uuid NOT NULL DEFAULT gen_random_uuid(),
 agent_id uuid NOT NULL,
 granted_by uuid NOT NULL,
 campaign_id uuid NOT NULL,
 audience_id uuid NOT NULL,
 audience_version bigint NOT NULL CHECK(audience_version >= 1),
 sender_id uuid NOT NULL,
 channel text NOT NULL CHECK(channel IN ('email', 'linkedin', 'whatsapp', 'sms')),
 expires_at timestamptz NOT NULL,
 outreach_cutoff_at timestamptz,
 max_new_contacts_per_day integer NOT NULL DEFAULT 25 CHECK(max_new_contacts_per_day BETWEEN 1 AND 1000),
 max_touches integer NOT NULL CHECK(max_touches BETWEEN 1 AND 50),
 total_budget integer NOT NULL CHECK(total_budget BETWEEN 1 AND 100000),
 revoked_at timestamptz,
 revoked_by uuid,
 revoked_reason text,
 version bigint NOT NULL DEFAULT 1 CHECK(version >= 1),
 created_at timestamptz NOT NULL DEFAULT now(),
 updated_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, id),
 CHECK((revoked_at IS NULL) = (revoked_by IS NULL)),
 CHECK(revoked_at IS NOT NULL OR revoked_reason IS NULL),
 CHECK(outreach_cutoff_at IS NULL OR outreach_cutoff_at <= expires_at),
 FOREIGN KEY(workspace_id, agent_id) REFERENCES actors(workspace_id, id),
 FOREIGN KEY(workspace_id, granted_by) REFERENCES actors(workspace_id, id),
 FOREIGN KEY(workspace_id, revoked_by) REFERENCES actors(workspace_id, id),
 FOREIGN KEY(workspace_id, campaign_id, audience_id) REFERENCES campaigns(workspace_id, id, audience_id),
 FOREIGN KEY(workspace_id, audience_id, audience_version) REFERENCES audience_versions(workspace_id, id, version),
 FOREIGN KEY(workspace_id, sender_id, channel) REFERENCES sender_accounts(workspace_id, id, channel)
);
CREATE INDEX grants_agent ON campaign_grants(workspace_id, agent_id, id);
CREATE INDEX grants_campaign ON campaign_grants(workspace_id, campaign_id, id);
CREATE INDEX grants_audience ON campaign_grants(workspace_id, audience_id);

-- Append-only version ledger for every grant creation, edit and revocation.
CREATE TABLE campaign_grant_versions (
 workspace_id uuid NOT NULL,
 id uuid NOT NULL,
 version bigint NOT NULL,
 actor_id uuid NOT NULL,
 snapshot jsonb NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, id, version),
 FOREIGN KEY(workspace_id, id) REFERENCES campaign_grants(workspace_id, id),
 FOREIGN KEY(workspace_id, actor_id) REFERENCES actors(workspace_id, id)
);
CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON campaign_grant_versions
 FOR EACH ROW EXECUTE FUNCTION refuse_history_change();

-- Frozen audience membership, contact version and resolved channel recipient per grant version.
-- Removing a member from the audience stamps revoked_at so re-adding cannot revive eligibility.
CREATE TABLE campaign_grant_recipients (
 workspace_id uuid NOT NULL,
 grant_id uuid NOT NULL,
 grant_version bigint NOT NULL CHECK(grant_version >= 1),
 contact_id uuid NOT NULL,
 contact_version bigint NOT NULL CHECK(contact_version >= 1),
 recipient text NOT NULL CHECK(recipient <> ''),
 revoked_at timestamptz,
 PRIMARY KEY(workspace_id, grant_id, grant_version, contact_id),
 FOREIGN KEY(workspace_id, grant_id) REFERENCES campaign_grants(workspace_id, id),
 FOREIGN KEY(workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);
CREATE INDEX grant_recipients_contact ON campaign_grant_recipients(workspace_id, contact_id);

-- Atomic execution usage ledger: at most one entry per touch across all workers.
CREATE TABLE campaign_grant_usage (
 workspace_id uuid NOT NULL,
 grant_id uuid NOT NULL,
 touch_id uuid NOT NULL,
 contact_id uuid NOT NULL,
 claimed_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, touch_id),
 FOREIGN KEY(workspace_id, grant_id) REFERENCES campaign_grants(workspace_id, id),
 FOREIGN KEY(workspace_id, touch_id) REFERENCES plan_touches(workspace_id, id),
 FOREIGN KEY(workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);
CREATE INDEX grant_usage_grant_contact ON campaign_grant_usage(workspace_id, grant_id, contact_id);
CREATE INDEX grant_usage_grant_claimed ON campaign_grant_usage(workspace_id, grant_id, claimed_at);

-- Atomic first-contact ledger for enforcing max_new_contacts_per_day across rolling 24h windows.
CREATE TABLE campaign_grant_contacts (
 workspace_id uuid NOT NULL,
 grant_id uuid NOT NULL,
 contact_id uuid NOT NULL,
 first_touch_id uuid NOT NULL,
 first_claimed_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id, grant_id, contact_id),
 FOREIGN KEY(workspace_id, grant_id) REFERENCES campaign_grants(workspace_id, id),
 FOREIGN KEY(workspace_id, first_touch_id) REFERENCES plan_touches(workspace_id, id),
 FOREIGN KEY(workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);
CREATE INDEX grant_contacts_daily ON campaign_grant_contacts(workspace_id, grant_id, first_claimed_at);

-- Link auto-authorized plan decisions to the exact grant version. Ordinary owner decisions keep
-- grant_id and grant_version NULL.
ALTER TABLE plan_decisions
 ADD COLUMN grant_id uuid,
 ADD COLUMN grant_version bigint,
 ADD CONSTRAINT plan_decisions_grant_pair CHECK((grant_id IS NULL) = (grant_version IS NULL)),
 ADD CONSTRAINT plan_decisions_grant_approved CHECK(grant_id IS NULL OR approved),
 ADD FOREIGN KEY(workspace_id, grant_id, grant_version) REFERENCES campaign_grant_versions(workspace_id, id, version);
CREATE INDEX decisions_grant ON plan_decisions(workspace_id, grant_id) WHERE grant_id IS NOT NULL;

-- Permanently invalidate grant-backed approvals whenever an agent loses autonomous sending
-- permission (disabled or send_mode <> 'allow'), and prevent reviving un-invalidated rows if
-- permission is restored later. Ordinary owner approvals (grant_id IS NULL) stay intact.
CREATE FUNCTION invalidate_grant_decisions_on_actor_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NOT (OLD.enabled AND OLD.can_write AND OLD.send_mode = 'allow') OR NOT (NEW.enabled AND NEW.can_write AND NEW.send_mode = 'allow') THEN
  WITH voided AS (
   UPDATE plan_decisions d
   SET invalidated_at = now(), invalidated_reason = 'agent autonomous permission revoked'
   FROM outreach_plans p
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

CREATE TRIGGER actors_grant_invalidation
 AFTER UPDATE OF enabled, can_write, send_mode ON actors
 FOR EACH ROW EXECUTE FUNCTION invalidate_grant_decisions_on_actor_change();

-- Preserve exact column order and types of plan_details (columns 1..18) and append grant_id.
-- Ordinary owner approvals (d.grant_id IS NULL) follow unchanged rules; grant-backed approvals
-- require active allow-mode agent authority, an active unexpired grant within cutoff, frozen
-- membership/contact_version/recipient match, no subsequent audience removal, and in-scope touches.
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
      AND g.agent_id = p.actor_id
      AND g.campaign_id = p.campaign_id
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
