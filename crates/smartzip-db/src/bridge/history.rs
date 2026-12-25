use super::{Change, Result, Snapshot};
use crate::history::{self, HistoryEntry, HistoryRepository};
use rusqlite::Connection;

fn memory(db: &Connection, hash: &str, size: i64) -> Result<Option<HistoryEntry>> {
    let mut record = HistoryRepository::new(db).previous_success(hash, size)?;
    if let Some(entry) = record.as_mut() {
        entry.local = false;
    }
    Ok(record)
}

pub(super) fn hydrate(db: &Connection, change: &mut Change) -> Result<()> {
    match change {
        Change::History { uid, entry } => *entry = history::find(db, uid)?,
        Change::Memory { hash, size, entry } => *entry = memory(db, hash, *size)?,
        _ => {}
    }
    Ok(())
}

pub(super) fn snapshot(db: &Connection, tag: &str, key: String, size: i64) -> Result<Snapshot> {
    Ok(match tag {
        "history" => Snapshot::History {
            entry: history::find(db, &key)?,
            uid: key,
        },
        "memory" => Snapshot::Memory {
            entry: memory(db, &key, size)?,
            hash: key,
            size,
        },
        "setting" => Snapshot::Setting {
            value: db.query_row("SELECT value FROM sz_settings WHERE name=?", [&key], |r| {
                r.get(0)
            })?,
            name: key,
        },
        _ => return Err("unknown metadata key".into()),
    })
}

fn valid(entry: &HistoryEntry, origin: Option<&str>) -> bool {
    entry.valid() && origin.is_none_or(|device| entry.device == device)
}

pub(super) fn event(
    db: &Connection,
    uid: &str,
    entry: Option<&HistoryEntry>,
    origin: Option<&str>,
) -> Result<()> {
    if uid.len() != 32 || !uid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid history id".into());
    }
    if let Some(entry) = entry {
        if !valid(entry, origin) {
            return Err("invalid terminal history entry".into());
        }
        if origin.is_some() && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sz_feed WHERE digest='history' AND hash=? AND bytes=-2)",
            [uid],|r|r.get::<_,bool>(0))? {
            // History ids never repeat. A missing row with a feed entry is a
            // permanent tombstone, not an invitation to replay an old record.
            return Ok(());
        }
        history::insert(db, Some(uid), entry)?;
    } else {
        db.execute("DELETE FROM operation_history WHERE uid=?", [uid])?;
    }
    Ok(())
}

pub(super) fn success(
    db: &Connection,
    hash: &str,
    size: i64,
    entry: Option<&HistoryEntry>,
    origin: Option<(&str, i64)>,
) -> Result<()> {
    if hash.is_empty() || hash.len() > 512 || size < 0 {
        return Err("invalid archive identity".into());
    }
    if let Some(entry) = entry {
        if !valid(entry, origin.map(|(device, _)| device))
            || entry.sample_hash.as_deref() != Some(hash)
            || entry.file_size != Some(size)
            || entry.kind != "extract"
            || entry.status != "completed"
        {
            return Err("invalid archive memory".into());
        }
        if let Some((_, cursor)) = origin {
            if db.query_row("SELECT EXISTS(SELECT 1 FROM sz_feed
                WHERE digest='memory' AND hash=?1 AND bytes=?2 AND seq>?3
                AND NOT EXISTS(SELECT 1 FROM archive_memory WHERE sample_hash=?1 AND file_size=?2))",
                (hash,size,cursor),|r|r.get::<_,bool>(0))? {
                return Ok(());
            }
        }
        history::remember(db, hash, size, entry)?;
    } else {
        db.execute(
            "DELETE FROM archive_memory WHERE sample_hash=? AND file_size=?",
            (hash, size),
        )?;
    }
    Ok(())
}
