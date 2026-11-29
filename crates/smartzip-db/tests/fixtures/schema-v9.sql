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

CREATE TABLE task_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            level TEXT NOT NULL,
            event_type TEXT NOT NULL,
            message TEXT NOT NULL,
            data_json TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            node_id TEXT,
            stage TEXT,
            attempt_id TEXT
        );

CREATE TABLE tasks (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            output_path TEXT,
            started_at TEXT NOT NULL,
            finished_at TEXT,
            inputs_json TEXT,
            priority INTEGER NOT NULL DEFAULT 1,
            queue_position INTEGER,
            config_snapshot_json TEXT,
            config_revision INTEGER NOT NULL DEFAULT 0,
            paused INTEGER NOT NULL DEFAULT 0,
            owner_epoch INTEGER NOT NULL DEFAULT 0,
            recoverable INTEGER NOT NULL DEFAULT 0,
            committed_output_files INTEGER NOT NULL DEFAULT 0,
            committed_output_bytes INTEGER NOT NULL DEFAULT 0,
            nested_candidate_count INTEGER NOT NULL DEFAULT 0
        );

CREATE TABLE file_extractions (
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
            node_id TEXT,
            parent_node_id TEXT,
            root_node_id TEXT,
            generation INTEGER,
            stage TEXT,
            execution_state TEXT,
            input_ref_json TEXT,
            input_version_json TEXT,
            artifact_refs_json TEXT,
            decision_json TEXT,
            commit_json TEXT,
            config_revision INTEGER,
            attempt_id TEXT
        );

CREATE TABLE known_files (
            sample_hash        TEXT NOT NULL,
            size               INTEGER NOT NULL,
            password_id        INTEGER REFERENCES passwords(id) ON DELETE SET NULL,
            confirmed_encoding TEXT,
            PRIMARY KEY (sample_hash, size)
        );

CREATE TABLE execution_owner (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            epoch INTEGER NOT NULL,
            session_id TEXT NOT NULL,
            acquired_at TEXT NOT NULL
        );

CREATE INDEX idx_task_events_task
            ON task_events(task_id);

CREATE INDEX idx_tasks_started_at ON tasks(started_at);

CREATE INDEX idx_tasks_status ON tasks(status);

CREATE INDEX idx_file_extractions_task   ON file_extractions(task_id);

CREATE INDEX idx_file_extractions_status ON file_extractions(status);

CREATE INDEX idx_file_extractions_dedup  ON file_extractions(sample_hash, file_size, created_at);

CREATE INDEX idx_passwords_rank ON passwords(
            disabled, pinned DESC, success_count DESC,
            COALESCE(last_success_at, '') DESC, failure_count ASC, id ASC
        );

CREATE UNIQUE INDEX idx_file_extractions_node_generation
            ON file_extractions(task_id, node_id, generation)
            WHERE node_id IS NOT NULL;

CREATE INDEX idx_file_extractions_ready
            ON file_extractions(task_id, execution_state, stage)
            WHERE node_id IS NOT NULL;

CREATE INDEX idx_file_extractions_pending
            ON file_extractions(task_id) WHERE status = 'pending';
