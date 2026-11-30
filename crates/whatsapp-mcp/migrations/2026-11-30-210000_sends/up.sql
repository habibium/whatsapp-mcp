-- Sends count across restarts. A read receipt marks messages this device has receipted.
ALTER TABLE messages ADD COLUMN read_receipt INTEGER NOT NULL DEFAULT 0;

CREATE TABLE sends (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sent_at INTEGER NOT NULL
);

CREATE INDEX sends_sent_at ON sends (sent_at);
