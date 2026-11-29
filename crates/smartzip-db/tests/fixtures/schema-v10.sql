CREATE TABLE passwords (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            value TEXT NOT NULL UNIQUE,
            source TEXT NOT NULL,
            pinned INTEGER NOT NULL DEFAULT 0,
            disabled INTEGER NOT NULL DEFAULT 0,
            success_count INTEGER NOT NULL DEFAULT 0,
            failure_count INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            last_success_at TEXT,
            last_failure_at TEXT
        );

CREATE TABLE tasks (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            output_path TEXT,
            started_at TEXT NOT NULL,
            finished_at TEXT,
            inputs_json TEXT,
            queue_position INTEGER,
            config_snapshot_json TEXT,
            diagnostics TEXT NOT NULL DEFAULT '[]'
        );

CREATE TABLE archive_results (
            id                   INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id              TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            input_path           TEXT NOT NULL,
            sample_hash          TEXT,
            file_size            INTEGER,
            offset               INTEGER,
            output_path          TEXT,
            has_password         INTEGER NOT NULL DEFAULT 0,
            password_id          INTEGER REFERENCES passwords(id) ON DELETE SET NULL,
            status               TEXT NOT NULL,
            reason               TEXT,
            encoding             TEXT,
            encoding_corrected   INTEGER NOT NULL DEFAULT 0,
            damaged_volumes_json TEXT,
            created_at           TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            test_report_json TEXT,
            details_json TEXT
        );

CREATE TABLE known_archives (
            sample_hash        TEXT NOT NULL,
            size               INTEGER NOT NULL,
            password_id        INTEGER REFERENCES passwords(id) ON DELETE SET NULL,
            confirmed_encoding TEXT,
            last_success_at TEXT,
            output_path TEXT,
            success_count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (sample_hash, size)
        );

CREATE TABLE archive_passwords (
    sample_hash TEXT NOT NULL,
    size INTEGER NOT NULL,
    password_id INTEGER NOT NULL REFERENCES passwords(id) ON DELETE CASCADE,
    PRIMARY KEY (sample_hash, size, password_id),
    FOREIGN KEY (sample_hash, size) REFERENCES known_archives(sample_hash, size) ON DELETE CASCADE
);

CREATE INDEX idx_tasks_started_at ON tasks(started_at);

CREATE INDEX idx_tasks_status ON tasks(status);

CREATE INDEX idx_archive_results_task   ON archive_results(task_id);

CREATE INDEX idx_archive_results_status ON archive_results(status);

CREATE INDEX idx_passwords_rank ON passwords(
            disabled, pinned DESC, success_count DESC,
            COALESCE(last_success_at, '') DESC, id ASC
        );
