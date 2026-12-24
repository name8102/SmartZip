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

INSERT INTO sz_out(payload)
 SELECT json_object('op','seed','value',value,'source',source,'pin',pinned,'disabled',disabled,
                    'delta',success_count,'last',last_success_at) FROM passwords;
INSERT INTO sz_out(payload)
 SELECT json_object('op','link','hash',sample_hash,'size',size,'value',value)
 FROM archive_passwords a JOIN passwords p ON p.id=a.password_id;
INSERT INTO sz_out(payload)
 SELECT json_object('op','encoding','hash',sample_hash,'size',size,'encoding',confirmed_encoding)
 FROM known_archives WHERE confirmed_encoding IS NOT NULL;

CREATE TRIGGER sz_new AFTER INSERT ON passwords WHEN (SELECT NOT applying FROM sz_state)
BEGIN
 INSERT INTO sz_out(payload) VALUES(json_object('op','add','value',NEW.value,'source',NEW.source,
  'pin',NEW.pinned,'disabled',NEW.disabled,'delta',NEW.success_count,'last',NEW.last_success_at));
END;
CREATE TRIGGER sz_changed AFTER UPDATE ON passwords WHEN (SELECT NOT applying FROM sz_state)
 AND (NEW.source!=OLD.source OR NEW.pinned!=OLD.pinned OR NEW.disabled!=OLD.disabled
      OR NEW.success_count!=OLD.success_count OR NEW.last_success_at IS NOT OLD.last_success_at)
BEGIN
 INSERT INTO sz_out(payload) VALUES(json_object('op','update','value',NEW.value,
  'source',CASE WHEN NEW.source!=OLD.source THEN NEW.source END,
  'pin',CASE WHEN NEW.pinned!=OLD.pinned THEN NEW.pinned END,
  'disabled',CASE WHEN NEW.disabled!=OLD.disabled THEN NEW.disabled END,
  'delta',NEW.success_count-OLD.success_count,'last',NEW.last_success_at));
END;
CREATE TRIGGER sz_delete AFTER DELETE ON passwords WHEN (SELECT NOT applying FROM sz_state)
BEGIN
 INSERT INTO sz_out(payload) VALUES(json_object('op','remove','value',OLD.value));
END;
CREATE TRIGGER sz_link AFTER INSERT ON archive_passwords WHEN (SELECT NOT applying FROM sz_state)
BEGIN
 INSERT INTO sz_out(payload) SELECT json_object('op','link','value',value,'hash',NEW.sample_hash,'size',NEW.size)
 FROM passwords WHERE id=NEW.password_id;
END;
CREATE TRIGGER sz_encoding AFTER INSERT ON known_archives WHEN NEW.confirmed_encoding IS NOT NULL
 AND (SELECT NOT applying FROM sz_state)
BEGIN
 INSERT INTO sz_out(payload) VALUES(json_object('op','encoding','hash',NEW.sample_hash,
  'size',NEW.size,'encoding',NEW.confirmed_encoding));
END;
CREATE TRIGGER sz_recode AFTER UPDATE OF confirmed_encoding ON known_archives
 WHEN NEW.confirmed_encoding IS NOT OLD.confirmed_encoding AND (SELECT NOT applying FROM sz_state)
BEGIN
 INSERT INTO sz_out(payload) VALUES(json_object('op','encoding','hash',NEW.sample_hash,
  'size',NEW.size,'encoding',NEW.confirmed_encoding));
END;
