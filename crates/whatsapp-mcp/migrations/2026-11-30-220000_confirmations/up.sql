-- One-time confirmation ids. Rows are deleted once `expires_at` has passed.
CREATE TABLE confirmations (
    id TEXT PRIMARY KEY NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE INDEX confirmations_expires_at ON confirmations (expires_at);
