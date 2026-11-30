-- Shares __diesel_schema_migrations with whatsapp-rust-sqlite-storage. Message tables come later.
CREATE TABLE IF NOT EXISTS whatsapp_mcp_meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
