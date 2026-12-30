-- Additive only. Explicit agent autonomy modes (`review`, `campaign`, `autonomous`) paired with
-- preserved `send_mode` (`deny`, `review`, `allow`):
-- - `review` => `send_mode = 'review'`
-- - `campaign` / `autonomous` => `send_mode = 'allow'`
-- - `send_mode = 'deny'` blocks sending while preserving the previous selection.
-- Legacy `allow` actors backfill to `campaign` and never auto-upgrade to `autonomous`.

ALTER TABLE actors
 ADD COLUMN autonomy_mode text;

UPDATE actors
SET autonomy_mode = CASE
 WHEN send_mode = 'allow' THEN 'campaign'
 ELSE 'review'
END;

ALTER TABLE actors
 ALTER COLUMN autonomy_mode SET NOT NULL,
 ADD CONSTRAINT actors_autonomy_mode_check
  CHECK (autonomy_mode IN ('review', 'campaign', 'autonomous')),
 ADD CONSTRAINT actors_send_autonomy_mode_check
  CHECK (
   (send_mode = 'allow' AND autonomy_mode IN ('campaign', 'autonomous'))
   OR (send_mode = 'review' AND autonomy_mode = 'review')
   OR send_mode = 'deny'
  );

-- Keep legacy/unaware writers that only supply `send_mode` consistent without ever
-- auto-upgrading `allow` to `autonomous`, while letting explicit inconsistent pairs
-- fail closed against `actors_send_autonomy_mode_check`.
CREATE FUNCTION sync_actor_autonomy_mode() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP = 'INSERT' THEN
  IF NEW.autonomy_mode IS NULL THEN
   NEW.autonomy_mode := CASE
    WHEN NEW.send_mode = 'allow' THEN 'campaign'
    ELSE 'review'
   END;
  END IF;
 ELSIF TG_OP = 'UPDATE' THEN
  IF NEW.send_mode IS DISTINCT FROM OLD.send_mode
   AND (NEW.send_mode = 'review' OR (NEW.send_mode = 'allow' AND OLD.autonomy_mode = 'review'))
   AND NEW.autonomy_mode IS NOT DISTINCT FROM OLD.autonomy_mode
  THEN
   NEW.autonomy_mode := CASE
    WHEN NEW.send_mode = 'allow' THEN 'campaign'
    ELSE 'review'
   END;
  END IF;
 END IF;
 RETURN NEW;
END
$$;

CREATE TRIGGER actors_sync_autonomy_mode
 BEFORE INSERT OR UPDATE ON actors
 FOR EACH ROW EXECUTE FUNCTION sync_actor_autonomy_mode();
