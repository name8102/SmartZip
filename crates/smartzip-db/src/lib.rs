//! SQLite persistence layer for SmartZip.

pub mod bridge;
pub mod file_extractions;
pub mod history;
pub mod known_archives;
pub mod library;
pub mod password;
pub mod sample_hash;
pub mod schema;
mod snapshot;
pub use snapshot::Snapshot;
pub mod task;
pub mod task_event;
pub mod timestamp;

use rusqlite::Connection;
use std::path::Path;

pub type Result<T> = std::result::Result<T, DbError>;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("unsupported database schema version {0}")]
    UnsupportedSchema(u32),
    #[error("{0}")]
    Snapshot(&'static str),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub struct SmartZipDb {
    conn: Connection,
    path: Option<std::path::PathBuf>,
}

impl SmartZipDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path.as_ref())?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let mut conn = Connection::open(path.as_ref())?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        schema::initialize(&mut conn)?;
        let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if journal != "wal" {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Self {
            conn,
            path: Some(path.as_ref().to_path_buf()),
        })
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let conn =
            Connection::open_with_flags(path.as_ref(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        schema::validate(&conn)?;
        Ok(Self {
            conn,
            path: Some(path.as_ref().into()),
        })
    }

    pub fn in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        schema::initialize(&mut conn)?;
        Ok(Self { conn, path: None })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Returns the file path if this is a persistent (on-disk) database,
    /// or `None` if it is an in-memory database.
    pub fn db_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}
