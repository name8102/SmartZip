use rusqlite::{Connection, TransactionBehavior};

/// The only supported database schema version.
pub const LATEST_VERSION: u32 = 13;

const SCHEMA: &str = r#"
CREATE TABLE passwords (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            value TEXT NOT NULL UNIQUE,
            source TEXT NOT NULL,
            pinned INTEGER NOT NULL DEFAULT 0,
            disabled INTEGER NOT NULL DEFAULT 0,
            success_count INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            last_success_at TEXT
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
            confirmed_encoding TEXT,
            last_success_at TEXT,
            output_path TEXT,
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

"#;

/// Initialize an empty database atomically, or open an existing current database.
pub fn initialize(conn: &mut Connection) -> crate::Result<()> {
    conn.pragma_update(None, "foreign_keys", "ON")?;
    if current_version(conn)? == LATEST_VERSION {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = current_version(&tx)?;
    if version == 0 {
        let objects: i64 = tx.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if objects != 0 {
            return Err(crate::DbError::UnsupportedSchema(version));
        }
        tx.execute_batch(SCHEMA)?;
    } else if version == 9 {
        migrate_v9(&tx)?;
    } else if version == 10 {
        tx.execute_batch(include_str!("migrate_v10.sql"))?;
    } else if !(11..=LATEST_VERSION).contains(&version) {
        return Err(crate::DbError::UnsupportedSchema(version));
    }
    if version < 12 {
        let linked = crate::bridge::configured(&tx)?;
        tx.execute_batch(include_str!("history.sql"))?;
        tx.execute(
            if linked {
                "INSERT INTO history_device SELECT 1,node FROM sz_state"
            } else {
                "INSERT INTO history_device VALUES(1,lower(hex(randomblob(16))))"
            },
            [],
        )?;
        tx.execute_batch(
            "INSERT INTO operation_history(local_task,device,kind,status,input_path,output_path,sample_hash,file_size,finished_at)
             SELECT task,device,kind,status,input_path,output_path,sample_hash,file_size,finished_at FROM history_projection;
             INSERT INTO archive_memory(sample_hash,file_size,device,output_path,finished_at)
             SELECT sample_hash,size,node,output_path,strftime('%Y-%m-%dT%H:%M:%SZ',last_success_at)
             FROM known_archives CROSS JOIN history_device
             WHERE strftime('%Y-%m-%dT%H:%M:%SZ',last_success_at) IS NOT NULL;"
        )?;
        if linked {
            tx.execute_batch(include_str!("bridge_settings.sql"))?;
            tx.execute_batch(include_str!("bridge_history.sql"))?;
        }
    }
    if version < 13 {
        // Local restart intent survives adoption of the task by the engine.
        // Neither a live task nor a retry request participates in sync.
        tx.execute_batch(
            "CREATE TABLE desktop_requests(
                task TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
                profile TEXT NOT NULL, request_json TEXT NOT NULL, position INTEGER NOT NULL
            );",
        )?;
        tx.pragma_update(None, "user_version", LATEST_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

/// Preserve task history, useful diagnostics, queued drafts and independent
/// archive knowledge. Do not reclaim staging paths named by old rows.
fn migrate_v9(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        r#"
        ALTER TABLE tasks RENAME TO old_tasks;
        ALTER TABLE passwords RENAME TO old_passwords;
        DROP INDEX idx_tasks_started_at;
        DROP INDEX idx_tasks_status;
        DROP INDEX idx_passwords_rank;
    "#,
    )?;
    tx.execute_batch(SCHEMA)?;
    tx.execute_batch(include_str!("migrate_v9.sql"))
}

/// Check the schema version without changing the database.
pub fn validate(conn: &Connection) -> crate::Result<()> {
    let version = current_version(conn)?;
    if version != LATEST_VERSION {
        return Err(crate::DbError::UnsupportedSchema(version));
    }
    Ok(())
}

pub fn current_version(conn: &Connection) -> rusqlite::Result<u32> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_and_reopens_current_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        initialize(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), LATEST_VERSION);
        conn.execute(
            "INSERT INTO passwords(value, source) VALUES ('secret', 'manual')",
            [],
        )
        .unwrap();
        initialize(&mut conn).unwrap();
        let value: String = conn
            .query_row("SELECT value FROM passwords", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "secret");
        validate(&conn).unwrap();
    }

    #[test]
    fn read_only_open_checks_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let db = crate::SmartZipDb::open(&path).unwrap();
            db.connection()
                .execute(
                    "INSERT INTO passwords(value, source) VALUES ('secret', 'manual')",
                    [],
                )
                .unwrap();
        }
        let db = crate::SmartZipDb::open_read_only(&path).unwrap();
        assert_eq!(current_version(db.connection()).unwrap(), LATEST_VERSION);
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 5).unwrap();
        drop(conn);
        assert!(matches!(
            crate::SmartZipDb::open_read_only(&path),
            Err(crate::DbError::UnsupportedSchema(5))
        ));
        let conn = Connection::open(&path).unwrap();
        let value: String = conn
            .query_row("SELECT value FROM passwords", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "secret");
    }

    #[test]
    fn rejects_old_and_unknown_databases_without_modification() {
        for version in [0, 5, 7, 8, LATEST_VERSION + 1] {
            let mut conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(
                "CREATE TABLE keep_data(value TEXT); INSERT INTO keep_data VALUES ('preserved');",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", version).unwrap();
            assert!(
                matches!(initialize(&mut conn), Err(crate::DbError::UnsupportedSchema(v)) if v == version)
            );
            assert!(validate(&conn).is_err());
            assert_eq!(current_version(&conn).unwrap(), version);
            let value: String = conn
                .query_row("SELECT value FROM keep_data", [], |row| row.get(0))
                .unwrap();
            assert_eq!(value, "preserved");
        }
    }
}
