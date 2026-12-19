-- V020: Overlays registered by a project's coordinator ( set_overlay, POST /api/overlays ). A project keeps its
-- overlay in its own repo ( <root>/task-graph-mcp/overlay-<name>.yaml ); the coordinator's session registers it,
-- and the server uses the last one registered under that name before any overlay file it has itself.
CREATE TABLE registered_overlays (
    name TEXT PRIMARY KEY,
    yaml TEXT NOT NULL,
    registered_by TEXT NOT NULL,
    registered_at INTEGER NOT NULL
);
