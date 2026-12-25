-- Terminal metadata only. A remote path is a historical label, never a
-- task, a file locator or evidence of an output on this machine.
CREATE TABLE history_device (
    id INTEGER PRIMARY KEY CHECK(id=1),
    node TEXT NOT NULL
);
CREATE TABLE operation_history (
    uid TEXT PRIMARY KEY NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    -- Local drill-down only. Never serialized or accepted from another device.
    local_task TEXT REFERENCES tasks(id) ON DELETE SET NULL,
    device TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    input_path TEXT,
    output_path TEXT,
    sample_hash TEXT,
    file_size INTEGER,
    finished_at TEXT NOT NULL
);
CREATE INDEX history_task ON operation_history(local_task) WHERE local_task IS NOT NULL;
CREATE INDEX history_recent ON operation_history(finished_at DESC,uid DESC);
CREATE INDEX history_archive ON operation_history(sample_hash,file_size,device,finished_at DESC)
    WHERE kind='extract' AND status='completed';
CREATE TABLE archive_memory (
    sample_hash TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    device TEXT NOT NULL,
    output_path TEXT,
    input_path TEXT,
    finished_at TEXT NOT NULL,
    PRIMARY KEY(sample_hash,file_size)
);

CREATE INDEX archive_memory_recent ON archive_memory(finished_at DESC);
CREATE INDEX archive_passwords_by_id ON archive_passwords(password_id);
CREATE INDEX password_library_display ON passwords(
    pinned DESC, success_count DESC, COALESCE(last_success_at, '') DESC, id
);

-- One result per input, or a task-level record if there was no input report.
-- Do not select diagnostics, details, credentials, drafts or request JSON.
CREATE VIEW history_projection AS
SELECT t.id AS task, d.node AS device,
    CASE WHEN t.kind IN ('extract','detect','test','compress','list','create','verify',
        'update','convert','recover','hash','open','write','edit','repair','checksum')
        THEN t.kind ELSE 'other' END AS kind,
    CASE WHEN a.status IN ('extracted','incremental','intact','completed','success') THEN 'completed'
         WHEN a.status IN ('failed','corrupt') THEN 'failed'
         WHEN a.status IN ('partial','cancelled','skipped') THEN a.status
         WHEN a.status IN ('batch_duplicate','history_skipped') THEN 'skipped'
         ELSE t.status END AS status,
    a.input_path, COALESCE(a.output_path,t.output_path) AS output_path,
    CASE WHEN length(a.sample_hash) BETWEEN 1 AND 512 THEN a.sample_hash END AS sample_hash,
    CASE WHEN a.file_size>=0 THEN a.file_size END AS file_size,
    strftime('%Y-%m-%dT%H:%M:%SZ',t.finished_at) AS finished_at
FROM tasks t CROSS JOIN history_device d LEFT JOIN archive_results a ON a.task_id=t.id
WHERE t.status IN ('completed','partial','failed','cancelled')
    AND strftime('%Y-%m-%dT%H:%M:%SZ',t.finished_at) IS NOT NULL;

CREATE TRIGGER record_terminal_history AFTER UPDATE OF status,finished_at ON tasks
WHEN NEW.finished_at IS NOT NULL AND
    (OLD.finished_at IS NULL OR OLD.status NOT IN ('completed','partial','failed','cancelled'))
BEGIN
    INSERT INTO operation_history(local_task,device,kind,status,input_path,output_path,sample_hash,file_size,finished_at)
    SELECT task,device,kind,status,input_path,output_path,sample_hash,file_size,finished_at
    FROM history_projection WHERE task=NEW.id;
END;

CREATE TRIGGER remember_new_output AFTER INSERT ON known_archives
WHEN NEW.last_success_at IS NOT NULL
BEGIN
    INSERT INTO archive_memory(sample_hash,file_size,device,output_path,finished_at)
    SELECT NEW.sample_hash,NEW.size,node,NEW.output_path,NEW.last_success_at FROM history_device WHERE id=1
    ON CONFLICT(sample_hash,file_size) DO UPDATE SET
        device=excluded.device, output_path=excluded.output_path, input_path=NULL, finished_at=excluded.finished_at
    WHERE excluded.finished_at>=archive_memory.finished_at;
END;
CREATE TRIGGER remember_changed_output AFTER UPDATE OF last_success_at,output_path ON known_archives
WHEN NEW.last_success_at IS NOT NULL
BEGIN
    INSERT INTO archive_memory(sample_hash,file_size,device,output_path,finished_at)
    SELECT NEW.sample_hash,NEW.size,node,NEW.output_path,NEW.last_success_at FROM history_device WHERE id=1
    ON CONFLICT(sample_hash,file_size) DO UPDATE SET
        device=excluded.device, output_path=excluded.output_path, input_path=NULL, finished_at=excluded.finished_at
    WHERE excluded.finished_at>=archive_memory.finished_at;
END;
