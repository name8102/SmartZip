//! Password and confirmed-encoding hints keyed by file identity.
//! Long-term archive knowledge independent of task history.

use crate::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownArchive {
    pub sample_hash: String,
    pub size: i64,
    pub confirmed_encoding: Option<String>,
}

pub struct KnownArchiveRepository<'a> {
    conn: &'a Connection,
}

impl<'a> KnownArchiveRepository<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn find(&self, sample_hash: &str, size: i64) -> Result<Option<KnownArchive>> {
        self.conn
            .query_row(
                "SELECT sample_hash, size, confirmed_encoding \
                 FROM known_archives WHERE sample_hash = ?1 AND size = ?2",
                params![sample_hash, size],
                |row| {
                    Ok(KnownArchive {
                        sample_hash: row.get(0)?,
                        size: row.get(1)?,
                        confirmed_encoding: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn password_ids(&self, hash: &str, size: i64) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ap.password_id FROM archive_passwords ap JOIN passwords p ON p.id=ap.password_id
             WHERE sample_hash=?1 AND size=?2 AND p.disabled=0
             ORDER BY p.pinned DESC,p.success_count DESC,p.last_success_at DESC,p.id"
        )?;
        let list = stmt.query_map((hash, size), |r| r.get(0))?;
        list.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    pub fn previous_success(
        &self,
        hash: &str,
        size: i64,
    ) -> Result<Option<(String, Option<std::path::PathBuf>)>> {
        self.conn.query_row(
            "SELECT last_success_at,output_path FROM known_archives WHERE sample_hash=?1 AND size=?2 AND last_success_at IS NOT NULL",
            (hash, size), |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.map(Into::into))),
        ).optional().map_err(Into::into)
    }

    pub fn record_success(
        &self,
        hash: &str,
        size: i64,
        output: Option<&std::path::Path>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO known_archives(sample_hash,size,last_success_at,output_path)
             VALUES (?1,?2,?3,?4) ON CONFLICT(sample_hash,size) DO UPDATE SET
             last_success_at=excluded.last_success_at, output_path=excluded.output_path",
            (
                hash,
                size,
                crate::timestamp::now_utc_iso8601(),
                output.map(|p| p.to_string_lossy()),
            ),
        )?;
        Ok(())
    }

    pub fn remember_passwords(&self, hash: &str, size: i64, passwords: &[i64]) -> Result<()> {
        if passwords.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO known_archives(sample_hash,size) VALUES (?1,?2)",
            (hash, size),
        )?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO archive_passwords(sample_hash,size,password_id)
                 SELECT ?1,?2,id FROM passwords WHERE id=?3",
            )?;
            for id in passwords {
                insert.execute((hash, size, id))?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remember_encoding(&self, hash: &str, size: i64, encoding: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO known_archives(sample_hash,size,confirmed_encoding) VALUES (?1,?2,?3)
             ON CONFLICT(sample_hash,size) DO UPDATE SET confirmed_encoding=excluded.confirmed_encoding",
            (hash, size, encoding),
        )?;
        Ok(())
    }
}
