-- Chats, contacts, messages and the history chunks held until they are imported.
CREATE TABLE chats (
    jid TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('contact', 'group')),
    name TEXT,
    last_message_at INTEGER
);

CREATE INDEX chats_recent ON chats (last_message_at);

CREATE TABLE contacts (
    jid TEXT PRIMARY KEY NOT NULL,
    phone_number TEXT,
    lid TEXT,
    address_book_name TEXT,
    first_name TEXT,
    push_name TEXT,
    business_name TEXT
);

CREATE INDEX contacts_phone ON contacts (phone_number);
CREATE INDEX contacts_lid ON contacts (lid);

CREATE TABLE lids (
    lid TEXT PRIMARY KEY NOT NULL,
    phone_number TEXT NOT NULL
);

CREATE TABLE messages (
    chat_jid TEXT NOT NULL,
    message_id TEXT NOT NULL,
    from_me INTEGER NOT NULL,
    sender_jid TEXT NOT NULL,
    sender_number TEXT,
    sender_push_name TEXT,
    sent_at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    body TEXT,
    file_name TEXT,
    reply_to TEXT,
    mentions TEXT NOT NULL DEFAULT '[]',
    edited INTEGER NOT NULL DEFAULT 0,
    reactions TEXT NOT NULL DEFAULT '[]',
    media TEXT,
    expires_at INTEGER,
    PRIMARY KEY (chat_jid, message_id)
);

CREATE INDEX messages_chat_sent ON messages (chat_jid, sent_at);
CREATE INDEX messages_sender_sent ON messages (sender_jid, sent_at);
CREATE INDEX messages_number_sent ON messages (sender_number, sent_at);

CREATE VIRTUAL TABLE messages_fts USING fts5 (
    body,
    file_name,
    content = 'messages',
    content_rowid = 'rowid'
);

CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts (rowid, body, file_name)
    VALUES (new.rowid, new.body, new.file_name);
END;

CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, body, file_name)
    VALUES ('delete', old.rowid, old.body, old.file_name);
END;

CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
    INSERT INTO messages_fts (messages_fts, rowid, body, file_name)
    VALUES ('delete', old.rowid, old.body, old.file_name);
    INSERT INTO messages_fts (rowid, body, file_name)
    VALUES (new.rowid, new.body, new.file_name);
END;

-- A chunk stays here from the moment it is durable until its messages are kept.
CREATE TABLE history_chunks (
    message_id TEXT PRIMARY KEY NOT NULL,
    chunk BLOB NOT NULL,
    received_at INTEGER NOT NULL
);

CREATE TABLE history_import (
    id INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
    progress INTEGER,
    imported INTEGER NOT NULL DEFAULT 0,
    last_chunk_at INTEGER
);

INSERT INTO history_import (id) VALUES (1);
