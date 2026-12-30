-- Installed once when this database opts in. Normal CLI, GUI and archive
-- workers need no IPC and commit their changes and the outbox together.
CREATE TABLE sz_state (
    id INTEGER PRIMARY KEY CHECK(id=1), node TEXT NOT NULL, role TEXT NOT NULL,
    cursor INTEGER NOT NULL DEFAULT 0, hub TEXT, applying INTEGER NOT NULL DEFAULT 0,
    last_sync TEXT, last_error TEXT
);
CREATE TABLE sz_peer (node TEXT PRIMARY KEY, ack INTEGER NOT NULL, last_sync TEXT NOT NULL);
CREATE TABLE sz_out (seq INTEGER PRIMARY KEY AUTOINCREMENT, payload TEXT NOT NULL);
-- Deletions use a fingerprint, not a retained copy of the password.
CREATE TABLE sz_keys (digest TEXT PRIMARY KEY, pid INTEGER UNIQUE REFERENCES passwords(id) ON DELETE CASCADE);
CREATE TABLE sz_feed (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, digest TEXT NOT NULL, hash TEXT NOT NULL, bytes INTEGER NOT NULL,
    UNIQUE(digest,hash,bytes)
);
CREATE INDEX sz_relation ON archive_passwords(password_id);
