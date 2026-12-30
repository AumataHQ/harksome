-- Additive only. An owner lets one agent administer another named agent. Removing the row revokes it.
-- Grants, revocations and every permission change are in events. The previous release ignores this table.
CREATE TABLE agent_delegations (
 workspace_id uuid NOT NULL, admin_id uuid NOT NULL, agent_id uuid NOT NULL, granted_by uuid NOT NULL,
 -- The last event before the grant. An owner's later permission change outranks the delegate.
 granted_after bigint NOT NULL, created_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY(workspace_id,admin_id,agent_id), CHECK(admin_id<>agent_id),
 FOREIGN KEY(workspace_id,admin_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,agent_id) REFERENCES actors(workspace_id,id),
 FOREIGN KEY(workspace_id,granted_by) REFERENCES actors(workspace_id,id)
);
CREATE INDEX events_replies ON events(workspace_id,id) WHERE kind='message.inbound';
