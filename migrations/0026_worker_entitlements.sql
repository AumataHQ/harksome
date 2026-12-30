-- Workers run without a console or agent session. Check before new claims only.
CREATE FUNCTION comet_subscription_active(uuid) RETURNS boolean
LANGUAGE sql STABLE AS $$
 SELECT EXISTS(
   SELECT 1 FROM workspaces w LEFT JOIN organizations o ON o.id=w.organization_id
   WHERE w.id=$1 AND (w.organization_id IS NULL OR o.status='active'
          OR (o.status='trialing' AND o.trial_ends_at>now()))
 )
$$;
