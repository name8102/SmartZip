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
            // Never shrink an administrator-provisioned shared file to 0600
            // when an owner accidentally omits the explicit sharing flag.
            let path = path.as_ref();
            if path
                .metadata()
                .is_ok_and(|file| file.permissions().mode() & 0o777 == 0o660)
                && path.parent().is_some_and(|parent| {
                    parent
                        .metadata()
                        .is_ok_and(|dir| dir.permissions().mode() & 0o7777 == 0o2770)
                })
            {
                return Err(
                    std::io::Error::other("use --shared-db for this managed database").into(),
                );
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Self::initialize(path.as_ref(), Connection::open(path.as_ref())?)
    }

    /// All members of this local Unix group must trust each other. SQLite
    /// creates WAL and SHM beside the database with the main file's mode.
    pub fn open_shared(path: &Path, read_only: bool) -> Result<Self> {
        #[cfg(not(unix))]
        {
            let _ = (path, read_only);
            Err(std::io::Error::other("shared databases require Unix").into())
        }
        #[cfg(unix)]
        {
            use rusqlite::OpenFlags;
            use std::{fs, io, os::unix::fs::MetadataExt};
            let invalid = || {
                io::Error::other("expected a pre-provisioned local SmartZip database (2770 directory, 0660 files, same group)")
            };
            let parent = path
                .parent()
                .filter(|_| path.is_absolute())
                .ok_or_else(invalid)?;
            let dir = fs::symlink_metadata(parent)?;
            if !dir.is_dir() || dir.mode() & 0o7777 != 0o2770 {
                return Err(invalid().into());
            }
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let mut name = path.as_os_str().to_owned();
                name.push(suffix);
                // The Unix VFS opens auxiliary files under the caller's umask,
                // then restores the database mode with fchmod. A concurrent
                // first opener may briefly observe a more restrictive mode.
                let mut retries = 5;
                let meta = loop {
                    match fs::symlink_metadata(&name) {
                        Ok(meta)
                            if !suffix.is_empty()
                                && meta.is_file()
                                && meta.mode() & 0o777 != 0o660
                                && retries > 0 =>
                        {
                            retries -= 1;
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(e) if !suffix.is_empty() && e.kind() == io::ErrorKind::NotFound => {
                            break None
                        }
                        result => break Some(result?),
                    }
                };
                let Some(meta) = meta else { continue };
                if !meta.is_file()
                    || meta.nlink() != 1
                    || meta.gid() != dir.gid()
                    || meta.mode() & 0o7777 != 0o660
                {
                    return Err(invalid().into());
                }
            }
            let flags = if read_only {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            } else {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            };
            let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
            if read_only {
                schema::validate(&conn)?;
                return Ok(Self {
                    conn,
                    path: Some(path.into()),
                });
            }
            Self::initialize(path, conn)
        }
    }

    fn initialize(path: &Path, mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        schema::initialize(&mut conn)?;
        let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if journal != "wal" {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Self {
            conn,
            path: Some(path.to_path_buf()),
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
