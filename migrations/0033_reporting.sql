-- Indexed workspace lookups for historical company and deal activity.
CREATE INDEX events_record_by_id ON events(workspace_id, (detail->>'id'), created_at)
 WHERE length(detail->>'id')=36;
CREATE INDEX events_record_by_record_id ON events(workspace_id, (detail->>'record_id'), created_at)
 WHERE length(detail->>'record_id')=36;
