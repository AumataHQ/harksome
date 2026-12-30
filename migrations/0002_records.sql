CREATE TABLE records (
    workspace_id uuid NOT NULL REFERENCES workspaces,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    kind text NOT NULL CHECK (kind IN ('company','deal','task','ticket','meeting')),
    title text NOT NULL,
    stage text NOT NULL DEFAULT '',
    notes text NOT NULL DEFAULT '',
    parent_id uuid,
    properties jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(properties) = 'object'),
    version bigint NOT NULL DEFAULT 1,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, id),
    CHECK (parent_id IS DISTINCT FROM id),
    FOREIGN KEY (workspace_id, parent_id) REFERENCES records(workspace_id, id)
);
CREATE INDEX records_recent ON records(workspace_id, updated_at DESC, id);
CREATE INDEX records_kind ON records(workspace_id, kind, id);
CREATE INDEX records_children ON records(workspace_id, parent_id, id);
CREATE TABLE record_contacts (
    workspace_id uuid NOT NULL,
    record_id uuid NOT NULL,
    contact_id uuid NOT NULL,
    PRIMARY KEY (workspace_id, record_id, contact_id),
    FOREIGN KEY (workspace_id, record_id) REFERENCES records(workspace_id, id),
    FOREIGN KEY (workspace_id, contact_id) REFERENCES contacts(workspace_id, id)
);
CREATE INDEX records_by_contact ON record_contacts(workspace_id, contact_id, record_id);
CREATE VIEW record_details AS
    SELECT r.*, ARRAY(
        SELECT link.contact_id FROM record_contacts link
        WHERE link.workspace_id = r.workspace_id AND link.record_id = r.id
        ORDER BY link.contact_id
    ) AS contact_ids
    FROM records r;
