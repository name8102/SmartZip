-- A key with a NULL value is a synced deletion. observed is the last local
-- projection, separate from a remote change still awaiting a file write.
CREATE TABLE sz_settings (
    name TEXT PRIMARY KEY, value TEXT, applying INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE sz_observed (name TEXT PRIMARY KEY, value TEXT NOT NULL);
ALTER TABLE sz_state ADD COLUMN watched INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sz_state ADD COLUMN config_error INTEGER NOT NULL DEFAULT 0;
