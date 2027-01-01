-- Workspace permission evaluation configuration (/v1/config/permission)
CREATE TABLE {prefix}_permission_configuration (
    workspace_id TEXT PRIMARY KEY,
    revision BIGINT NOT NULL CHECK (revision > 0),
    data {json} NOT NULL
)
