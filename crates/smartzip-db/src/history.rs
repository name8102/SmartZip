//! Historical facts are independent of runnable tasks and of local skip decisions.
use crate::{timestamp, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryEntry {
    pub device: String,
    pub kind: String,
    pub status: String,
    pub input_path: Option<String>,
    pub output_path: Option<String>,
    pub sample_hash: Option<String>,
    pub file_size: Option<i64>,
    pub finished_at: String,
    #[serde(default)]
    pub local: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct NewHistory<'a> {
    pub kind: &'a str,
    pub status: &'a str,
    pub input_path: Option<&'a str>,
    pub output_path: Option<&'a str>,
    pub sample_hash: Option<&'a str>,
    pub file_size: Option<i64>,
}

impl HistoryEntry {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            device: row.get(0)?,
            kind: row.get(1)?,
            status: row.get(2)?,
            input_path: row.get(3)?,
            output_path: row.get(4)?,
            sample_hash: row.get(5)?,
            file_size: row.get(6)?,
            finished_at: row.get(7)?,
            local: row.get(8)?,
        })
    }
    pub(crate) fn valid(&self) -> bool {
        self.device.len() == 32
            && self.device.bytes().all(|b| b.is_ascii_hexdigit())
            && matches!(
                self.kind.as_str(),
                "extract"
                    | "detect"
                    | "test"
                    | "compress"
                    | "list"
                    | "create"
                    | "verify"
                    | "update"
                    | "convert"
                    | "recover"
                    | "hash"
                    | "open"
                    | "write"
                    | "edit"
                    | "repair"
                    | "checksum"
                    | "other"
            )
            && matches!(
                self.status.as_str(),
                "completed" | "partial" | "failed" | "cancelled" | "skipped"
            )
            && self.file_size.is_none_or(|s| s >= 0)
            && self
                .sample_hash
                .as_ref()
                .is_none_or(|s| !s.is_empty() && s.len() <= 512 && !s.contains('\0'))
            && [&self.input_path, &self.output_path]
                .into_iter()
                .flatten()
                .all(|p| p.len() <= 16384 && !p.contains('\0'))
            && self.finished_at.len() == 20
            && self
                .finished_at
                .bytes()
                .zip(b"0000-00-00T00:00:00Z")
                .all(|(c, &expected)| {
                    if expected == b'0' {
                        c.is_ascii_digit()
                    } else {
                        c == expected
                    }
                })
    }
}

/// An optional link for local detail; the identifier is never part of replication.
#[derive(Clone, Debug)]
pub struct HistoryItem {
    pub id: String,
    pub local_task: Option<String>,
    pub entry: HistoryEntry,
}

#[derive(Clone, Default, Debug)]
pub struct HistoryFilter<'a> {
    pub text: &'a str,
    pub status: &'a str,
    pub local_only: bool,
    pub archives: bool,
}

const MEMORY:&str="SELECT m.device,'extract' AS kind,'completed' AS status,coalesce(m.input_path,
    (SELECT input_path FROM operation_history h WHERE h.kind='extract' AND h.status='completed'
     AND h.sample_hash=m.sample_hash AND h.file_size=m.file_size AND h.device=m.device
     AND h.output_path IS m.output_path ORDER BY h.finished_at DESC LIMIT 1)) AS input_path,
    m.output_path,m.sample_hash,m.file_size,m.finished_at,m.device=(SELECT node FROM history_device) AS local,
    m.sample_hash || ':' || m.file_size AS uid,NULL AS local_task FROM archive_memory m";

pub struct HistoryRepository<'a> {
    conn: &'a Connection,
}
impl<'a> HistoryRepository<'a> {
    pub fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn list(&self, limit: usize, offset: usize) -> Result<Vec<HistoryEntry>> {
        let mut stmt=self.conn.prepare_cached(
            "SELECT h.device,h.kind,h.status,h.input_path,h.output_path,h.sample_hash,h.file_size,h.finished_at,
             h.device=(SELECT node FROM history_device) FROM operation_history h
             ORDER BY h.finished_at DESC,h.uid DESC LIMIT ? OFFSET ?")?;
        let rows = stmt.query_map(
            (
                limit.min(1000) as i64,
                i64::try_from(offset).unwrap_or(i64::MAX),
            ),
            HistoryEntry::from_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Search both local and synchronized records. Only an originating device
    /// may resolve a history row to a task; remote paths never require stat().
    pub fn search(
        &self,
        filter: HistoryFilter<'_>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<HistoryItem>> {
        let records = if filter.archives {
            MEMORY
        } else {
            "SELECT device,kind,status,input_path,output_path,sample_hash,file_size,finished_at,
            device=(SELECT node FROM history_device) AS local,uid,local_task FROM operation_history"
        };
        let mut stmt=self.conn.prepare_cached(&format!(
            "SELECT * FROM ({records})
             WHERE (?1='' OR status=?1) AND (NOT ?2 OR local)
             AND (?3='' OR instr(lower(input_path),lower(?3)) OR instr(lower(output_path),lower(?3))
                 OR instr(datetime(finished_at,'localtime'),?3) OR instr(device,lower(?3)) OR instr(kind,lower(?3)))
             ORDER BY finished_at DESC,uid DESC LIMIT ?4 OFFSET ?5"))?;
        let rows = stmt.query_map(
            (
                filter.status,
                filter.local_only,
                filter.text,
                limit.min(1000) as i64,
                i64::try_from(offset).unwrap_or(i64::MAX),
            ),
            |row| {
                let entry = HistoryEntry::from_row(row)?;
                Ok(HistoryItem {
                    id: row.get(9)?,
                    local_task: if entry.local { row.get(10)? } else { None },
                    entry,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The label may point to a removed output or to a different device entirely.
    pub fn previous_success(&self, hash: &str, size: i64) -> Result<Option<HistoryEntry>> {
        Ok(self
            .conn
            .prepare_cached(&format!("{MEMORY} WHERE m.sample_hash=? AND m.file_size=?"))?
            .query_row((hash, size), HistoryEntry::from_row)
            .optional()?)
    }

    /// For hosts without a task recorder. Existing task finalization already projects history.
    pub fn record(&self, row: NewHistory<'_>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let entry = HistoryEntry {
            device: tx.query_row("SELECT node FROM history_device", [], |r| r.get(0))?,
            kind: row.kind.into(),
            status: row.status.into(),
            input_path: row.input_path.map(str::to_owned),
            output_path: row.output_path.map(str::to_owned),
            sample_hash: row.sample_hash.map(str::to_owned),
            file_size: row.file_size,
            finished_at: timestamp::now_utc_iso8601(),
            local: true,
        };
        if !entry.valid() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid terminal history entry",
            )
            .into());
        }
        insert(&tx, None, &entry)?;
        if entry.kind == "extract" && entry.status == "completed" {
            if let (Some(hash), Some(size)) = (row.sample_hash, row.file_size) {
                remember(&tx, hash, size, &entry)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Shared history and shared archive memory are explicitly cleared separately.
    pub fn clear(&self, archives: bool) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let count = if archives {
            let known = tx.execute("DELETE FROM known_archives", [])?;
            tx.execute("DELETE FROM archive_memory", [])?.max(known)
        } else {
            tx.execute("DELETE FROM tasks WHERE finished_at IS NOT NULL", [])?;
            tx.execute("DELETE FROM operation_history", [])?
        };
        tx.commit()?;
        Ok(count)
    }
}

pub(crate) fn find(conn: &Connection, uid: &str) -> rusqlite::Result<Option<HistoryEntry>> {
    conn.query_row(
        "SELECT device,kind,status,input_path,output_path,sample_hash,file_size,finished_at,0
        FROM operation_history WHERE uid=?",
        [uid],
        HistoryEntry::from_row,
    )
    .optional()
}

pub(crate) fn insert(
    conn: &Connection,
    uid: Option<&str>,
    entry: &HistoryEntry,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO operation_history(uid,device,kind,status,input_path,output_path,sample_hash,file_size,finished_at)
         VALUES(coalesce(?,lower(hex(randomblob(16)))),?,?,?,?,?,?,?,?)",
        params![uid,entry.device,entry.kind,entry.status,entry.input_path,entry.output_path,entry.sample_hash,entry.file_size,entry.finished_at]
    )?;
    Ok(())
}

pub(crate) fn remember(
    conn: &Connection,
    hash: &str,
    size: i64,
    entry: &HistoryEntry,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO archive_memory(sample_hash,file_size,device,input_path,output_path,finished_at)
         VALUES(?,?,?,?,?,?) ON CONFLICT(sample_hash,file_size) DO UPDATE SET
         device=excluded.device,input_path=excluded.input_path,output_path=excluded.output_path,finished_at=excluded.finished_at
         WHERE excluded.finished_at>=archive_memory.finished_at",
        params![hash,size,entry.device,entry.input_path,entry.output_path,entry.finished_at]
    )?;
    Ok(())
}
