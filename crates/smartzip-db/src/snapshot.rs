//! Copy a pinned SQLite read transaction, not the main file alone. Database
//! backups contain local secrets and synchronization identity; they are not
//! portable sync imports.
mod path;

use crate::{bridge, schema, DbError, Result, SmartZipDb};
use path::{Source, Staging};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags, Transaction, TransactionBehavior,
};
use std::{path::Path, time::Duration};

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct Snapshot {
    pub bytes: u64,
    pub source_version: u32,
    pub version: u32,
    pub sync_configured: bool,
}

impl SmartZipDb {
    /// Snapshot committed state, including WAL. Never overwrites the destination.
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<Snapshot> {
        snapshot(self.connection(), None, destination.as_ref(), false).map_err(sanitize)
    }

    /// Snapshot a current or supported legacy file without upgrading it.
    /// Can run on a worker thread while the normal database remains open.
    pub fn backup_file(
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
    ) -> Result<Snapshot> {
        copy_file(source.as_ref(), destination.as_ref(), false).map_err(sanitize)
    }

    /// Same-device relocation only. Stop all users (including sync) and
    /// activate just one copy. The old database is NOT deleted or upgraded.
    pub fn migrate_offline(
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
    ) -> Result<Snapshot> {
        copy_file(source.as_ref(), destination.as_ref(), true).map_err(sanitize)
    }
}

const BUSY: &str = "database busy; close SmartZip and syncing processes before migrating";
const INVALID: &str = "database integrity or SmartZip schema check failed";
fn sanitize(error: DbError) -> DbError {
    // SQLite diagnostics may contain SQL fragments or values from a damaged
    // schema. Never propagate them to CLI logs or GUI error reports.
    match error {
        DbError::Sqlite(e)
            if matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) =>
        {
            DbError::Snapshot(BUSY)
        }
        DbError::Sqlite(e)
            if matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DiskFull)) =>
        {
            DbError::Snapshot("insufficient space for database snapshot")
        }
        DbError::Sqlite(_) | DbError::Json(_) => DbError::Snapshot(
            "database copy or upgrade failed; check schema, permissions and space",
        ),
        other => other,
    }
}

fn open(path: &Path, write: bool) -> Result<Connection> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    conn.pragma_update(None, "trusted_schema", "OFF")?;
    Ok(conn)
}

fn copy_file(source: &Path, destination: &Path, migrate: bool) -> Result<Snapshot> {
    let src = Source::new(source)?;
    let conn = open(&src.path, migrate)?;
    if migrate {
        if conn.is_readonly(rusqlite::MAIN_DB)? {
            return Err(DbError::Snapshot(
                "offline migration requires exclusive access to the source",
            ));
        }
        conn.busy_timeout(Duration::ZERO)?;
        // Preserve committed pages in an existing WAL, even after a previous
        // crash. Closing the copy connection must not checkpoint the original.
        if src.has_wal()? {
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
        }
        // Retain SQLite's exclusive lock through publication, without a write
        // transaction on the source while sqlite3_backup_step is reading.
        conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; ROLLBACK;")?;
    } else {
        conn.busy_timeout(Duration::from_secs(5))?;
    }
    snapshot(&conn, Some(&src), destination, migrate)
}

fn check_schema(db: &Connection) -> Result<u32> {
    let version = schema::current_version(db)?;
    if !(9..=schema::LATEST_VERSION).contains(&version) {
        return Err(DbError::UnsupportedSchema(version));
    }
    let mut table = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?")?;
    let common = ["tasks", "passwords"];
    let archive: &[&str] = if version == 9 {
        &[
            "task_events",
            "file_extractions",
            "known_files",
            "execution_owner",
        ]
    } else {
        &["archive_results", "known_archives", "archive_passwords"]
    };
    let history: &[&str] = if version >= 12 {
        &["history_device", "operation_history", "archive_memory"]
    } else {
        &[]
    };
    let queue: &[&str] = if version >= 13 {
        &["desktop_requests"]
    } else {
        &[]
    };
    for name in common.iter().chain(archive).chain(history).chain(queue) {
        if !table.exists([name])? {
            return Err(DbError::Snapshot(INVALID));
        }
    }
    // Check the shared schema without fetching password or task content.
    db.prepare("SELECT id,value,source,pinned,disabled,success_count FROM passwords LIMIT 0")?;
    db.prepare(
        "SELECT id,kind,status,started_at,finished_at,config_snapshot_json FROM tasks LIMIT 0",
    )?;
    if bridge::configured(db)? {
        db.prepare("SELECT seq,payload FROM sz_out LIMIT 0")?;
        if !db.prepare("SELECT 1 FROM sz_state WHERE id=1 AND length(node)>0 AND role IN ('hub','client','passwords') AND cursor>=0")?.exists([])? {
            return Err(DbError::Snapshot(INVALID));
        }
    }
    Ok(version)
}

fn snapshot(
    source: &Connection,
    file: Option<&Source>,
    destination: &Path,
    migrate: bool,
) -> Result<Snapshot> {
    if !source.is_autocommit() {
        return Err(DbError::Snapshot(
            "finish the current transaction before backup",
        ));
    }
    let stage = Staging::new(destination)?;
    let mut dst = open(stage.file.path(), true)?;
    let read = Transaction::new_unchecked(source, TransactionBehavior::Deferred)?;
    let source_version = check_schema(&read)?;
    let sync_configured = bridge::configured(&read)?;
    {
        let copy = Backup::new(&read, &mut dst)?;
        loop {
            match copy.step(256)? {
                StepResult::Done => break,
                StepResult::More => continue,
                _ => return Err(DbError::Snapshot(BUSY)),
            }
        }
    }
    read.commit()?;
    // The backup must be independently usable on a read-only mount: do not
    // publish a file that depends on a staging WAL or shared-memory sidecar.
    let mode: String = dst.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    if mode != "delete" {
        return Err(DbError::Snapshot(INVALID));
    }
    if migrate {
        schema::initialize(&mut dst)?;
        schema::validate(&dst)?;
    }
    let version = check_schema(&dst)?;
    if (!migrate && source_version != version)
        || bridge::configured(&dst)? != sync_configured
        || dst.query_row("PRAGMA integrity_check(1)", [], |row| {
            row.get::<_, String>(0)
        })? != "ok"
        || dst.prepare("PRAGMA foreign_key_check")?.exists([])?
    {
        return Err(DbError::Snapshot(INVALID));
    }
    dst.close().map_err(|(_, error)| error)?;
    if let Some(src) = file {
        src.check()?;
    }
    let bytes = stage.publish()?;
    Ok(Snapshot {
        bytes,
        source_version,
        version,
        sync_configured,
    })
}
