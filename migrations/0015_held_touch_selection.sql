-- Keep hold age for the operator while rotating checked rows behind waiting work.
ALTER TABLE touch_holds ADD COLUMN last_checked_at timestamptz;
