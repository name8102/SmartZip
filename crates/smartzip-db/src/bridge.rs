//! FileFlux carries opaque JSON lines. The hub serializes writes; a durable
//! per-device sequence makes a lost reply safe even for additive statistics.
//! Clients send local mutations *before* applying authoritative snapshots.
//! Only terminal history labels cross devices. No task, credential, event,
//! or local proof of publication is reconstructed from them.
mod history;
pub mod settings;
use crate::history::HistoryEntry;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::error::Error;

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;
pub const MAX_LINE: usize = 1024 * 1024;
const BATCH: usize = 512;
const VERSION: u8 = 2;

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Change {
    History {
        uid: String,
        entry: Option<HistoryEntry>,
    },
    Memory {
        hash: String,
        size: i64,
        entry: Option<HistoryEntry>,
    },
    Setting {
        name: String,
        value: Option<String>,
        seed: bool,
    },
    Seed {
        value: String,
        source: String,
        pin: i64,
        disabled: i64,
        delta: i64,
        last: Option<String>,
    },
    Add {
        value: String,
        source: String,
        pin: i64,
        disabled: i64,
        delta: i64,
        last: Option<String>,
    },
    Update {
        value: String,
        source: Option<String>,
        pin: Option<i64>,
        disabled: Option<i64>,
        delta: i64,
        last: Option<String>,
    },
    Remove {
        value: String,
    },
    Link {
        value: String,
        hash: String,
        size: i64,
    },
    Encoding {
        hash: String,
        size: i64,
        encoding: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    version: u8,
    device: String,
    hub: Option<String>,
    cursor: i64,
    more: bool,
    changes: Vec<(i64, Change)>,
}

#[derive(Serialize, Deserialize)]
pub struct Response {
    version: u8,
    hub: String,
    ack: i64,
    cursor: i64,
    more: bool,
    items: Vec<Snapshot>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Snapshot {
    History {
        uid: String,
        entry: Option<HistoryEntry>,
    },
    Memory {
        hash: String,
        size: i64,
        entry: Option<HistoryEntry>,
    },
    Setting {
        name: String,
        value: Option<String>,
    },
    Removed {
        digest: String,
    },
    Password {
        value: String,
        source: String,
        pin: bool,
        disabled: bool,
        count: i64,
        last: Option<String>,
        link: Option<(String, i64)>,
    },
    Encoding {
        hash: String,
        size: i64,
        encoding: String,
    },
}

fn digest(value: &str) -> String {
    blake3::hash(value.as_bytes()).to_hex().to_string()
}

pub fn configured(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sz_state')",
        [],
        |r| r.get(0),
    )
}

pub fn start(db: &mut Connection, hub: bool) -> Result<()> {
    start_role(db, if hub { "hub" } else { "client" })
}

/// A receive-only replica never installs local change capture or seeds an outbox.
pub fn start_passwords_only(db: &mut Connection) -> Result<()> {
    start_role(db, "passwords")
}

fn start_role(db: &mut Connection, role: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !configured(&tx)? {
        tx.execute_batch(include_str!("bridge_base.sql"))?;
        tx.execute_batch(include_str!("bridge_settings.sql"))?;
        tx.execute(
            "INSERT INTO sz_state(id,node,role) SELECT 1,node,? FROM history_device",
            [role],
        )?;
        if role != "passwords" {
            tx.execute_batch(include_str!("bridge.sql"))?;
            tx.execute_batch(include_str!("bridge_history.sql"))?;
        }
    } else if !tx.query_row("SELECT role=? FROM sz_state", [role], |r| {
        r.get::<_, bool>(0)
    })? {
        return Err("database already used by a different bridge role".into());
    }
    tx.commit()?;
    Ok(())
}

pub fn pending(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM sz_out)", [], |r| r.get(0))
}

pub fn request(db: &Connection) -> Result<Request> {
    let tx = db.unchecked_transaction()?;
    let (device, hub, cursor, passwords_only) = tx.query_row(
        "SELECT node,hub,cursor,role='passwords' FROM sz_state",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, bool>(3)?)),
    )?;
    let mut req = Request {
        version: VERSION,
        device,
        hub,
        cursor,
        more: false,
        changes: vec![],
    };
    if passwords_only {
        return Ok(req);
    }
    let mut left = MAX_LINE - 512;
    let mut stmt = tx.prepare("SELECT seq,payload FROM sz_out ORDER BY seq LIMIT ?")?;
    let mut rows = stmt.query([BATCH as i64 + 1])?;
    while let Some(row) = rows.next()? {
        let mut change: Change = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        history::hydrate(&tx, &mut change)?;
        let cost = serde_json::to_vec(&change)?.len() + 32;
        if req.changes.len() == BATCH || cost > left {
            if req.changes.is_empty() {
                return Err("local record exceeds sync frame".into());
            }
            req.more = true;
            break;
        }
        left -= cost;
        req.changes.push((row.get(0)?, change));
    }
    Ok(req)
}

fn index_password(db: &Connection, value: &str) -> rusqlite::Result<String> {
    let key = digest(value);
    db.execute(
        "INSERT OR IGNORE INTO sz_keys(digest,pid) SELECT ?1,id FROM passwords WHERE value=?2",
        (&key, value),
    )?;
    Ok(key)
}

// Each key has exactly one current snapshot. Replacing moves it past all
// previously issued cursors, avoiding a permanent per-extraction event log.
fn compact(db: &Connection) -> Result<()> {
    if !pending(db)? {
        return Ok(());
    }
    let mut rows = db.prepare("SELECT payload FROM sz_out ORDER BY seq")?;
    let mut changes = rows.query([])?;
    let mut feed =
        db.prepare_cached("INSERT OR REPLACE INTO sz_feed(digest,hash,bytes) VALUES(?,?,?)")?;
    while let Some(row) = changes.next()? {
        let change: Change = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
        match change {
            Change::History { uid, .. } => {
                feed.execute(("history", uid, -2))?;
            }
            Change::Memory { hash, size, .. } => {
                feed.execute(("memory", hash, size))?;
            }
            Change::Setting { .. } => return Err("unexpected queued hub setting".into()),
            Change::Link { value, hash, size } => {
                feed.execute((digest(&value), hash, size))?;
            }
            Change::Encoding { hash, size, .. } => {
                feed.execute(("", hash, size))?;
            }
            Change::Remove { value } => {
                let key = digest(&value);
                db.execute("DELETE FROM sz_feed WHERE digest=?", [&key])?;
                feed.execute((key, "", -1))?;
            }
            Change::Add { value, .. }
            | Change::Seed { value, .. }
            | Change::Update { value, .. } => {
                feed.execute((index_password(db, &value)?, "", -1))?;
            }
        }
    }
    db.execute("DELETE FROM sz_out", [])?;
    Ok(())
}

fn ensure_archive(db: &Connection, hash: &str, size: i64) -> Result<()> {
    if hash.is_empty() || hash.len() > 512 || size < 0 {
        return Err("invalid archive identity".into());
    }
    db.execute(
        "INSERT OR IGNORE INTO known_archives(sample_hash,size) VALUES(?,?)",
        (hash, size),
    )?;
    Ok(())
}

fn encoding(db: &Connection, hash: &str, size: i64, name: &str) -> Result<()> {
    if name.len() > 512 {
        return Err("invalid encoding".into());
    }
    ensure_archive(db, hash, size)?;
    db.execute(
        "UPDATE known_archives SET confirmed_encoding=? WHERE sample_hash=? AND size=?",
        (name, hash, size),
    )?;
    Ok(())
}

fn link(db: &Connection, hash: &str, size: i64, value: &str) -> Result<()> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM passwords WHERE value=?)",
        [value],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    ensure_archive(db, hash, size)?;
    db.execute("INSERT OR IGNORE INTO archive_passwords(sample_hash,size,password_id) SELECT ?,?,id FROM passwords WHERE value=?",(hash,size,value))?;
    Ok(())
}

fn valid_stats(delta: i64, last: &Option<String>) -> bool {
    (0..=i64::MAX / 2).contains(&delta) && last.as_ref().is_none_or(|s| s.len() <= 128)
}

fn merge(
    db: &Connection,
    change: &Change,
    cursor: i64,
    device: &str,
    check: settings::Validator,
) -> Result<()> {
    match change {
        Change::History { uid, entry } => history::event(db, uid, entry.as_ref(), Some(device))?,
        Change::Memory { hash, size, entry } => {
            history::success(db, hash, *size, entry.as_ref(), Some((device, cursor)))?
        }
        Change::Setting { name, value, seed } => {
            settings::validate(name, value.as_deref(), check)?;
            settings::merge(db, name, value.as_deref(), *seed)?;
        }
        Change::Add {
            value,
            source,
            pin,
            disabled,
            delta,
            last,
        }
        | Change::Seed {
            value,
            source,
            pin,
            disabled,
            delta,
            last,
        } => {
            if !matches!(pin, 0 | 1) || !matches!(disabled, 0 | 1) || !valid_stats(*delta, last) {
                return Err("invalid password seed".into());
            }
            // Unseen tombstones win over a late offline import. An explicit
            // new addition after observing the delete is intentional.
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sz_feed f LEFT JOIN sz_keys k USING(digest)
                WHERE digest=? AND bytes=-1 AND seq>? AND k.pid IS NULL)",
                (digest(value), cursor),
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(());
            }
            db.execute("INSERT INTO passwords(value,source,pinned,disabled,success_count,last_success_at)
                VALUES(?,?,?,?,?,?) ON CONFLICT(value) DO UPDATE SET
                pinned=MAX(passwords.pinned,excluded.pinned), disabled=MAX(passwords.disabled,excluded.disabled),
                success_count=passwords.success_count+excluded.success_count,
                last_success_at=NULLIF(MAX(COALESCE(passwords.last_success_at,''),COALESCE(excluded.last_success_at,'')),'')",
                params![value,source,pin,disabled,delta,last])?;
        }
        Change::Update {
            value,
            source,
            pin,
            disabled,
            delta,
            last,
        } => {
            if !matches!(pin, None | Some(0 | 1))
                || !matches!(disabled, None | Some(0 | 1))
                || !valid_stats(*delta, last)
            {
                return Err("invalid password update".into());
            }
            db.execute("UPDATE passwords SET source=coalesce(?,source),pinned=coalesce(?,pinned),disabled=coalesce(?,disabled),
                success_count=success_count+?,last_success_at=NULLIF(MAX(COALESCE(last_success_at,''),COALESCE(?,'')),''),
                updated_at=CURRENT_TIMESTAMP WHERE value=?",params![source,pin,disabled,delta,last,value])?;
        }
        Change::Remove { value } => {
            db.execute("DELETE FROM passwords WHERE value=?", [value])?;
        }
        Change::Link { hash, size, value } => link(db, hash, *size, value)?,
        Change::Encoding {
            hash,
            size,
            encoding: Some(name),
        } => encoding(db, hash, *size, name)?,
        Change::Encoding { encoding: None, .. } => {}
    }
    Ok(())
}

fn snapshots(db: &Connection, reply: &mut Response) -> Result<()> {
    let mut stmt=db.prepare(
        "SELECT f.seq,f.digest,f.hash,f.bytes,p.value,p.source,p.pinned,p.disabled,p.success_count,p.last_success_at,
                a.confirmed_encoding
         FROM sz_feed f LEFT JOIN sz_keys k USING(digest)
         LEFT JOIN passwords p ON p.id=k.pid
         LEFT JOIN known_archives a ON a.sample_hash=f.hash AND a.size=f.bytes
         WHERE f.seq>? AND (f.bytes<0 OR f.digest='memory' OR (f.digest='' AND a.confirmed_encoding IS NOT NULL)
         OR EXISTS(SELECT 1 FROM archive_passwords q WHERE q.sample_hash=f.hash AND q.size=f.bytes AND q.password_id=p.id))
         ORDER BY f.seq LIMIT ?")?;
    let mut rows = stmt.query((reply.cursor, BATCH as i64 + 1))?;
    let mut left = MAX_LINE - 512;
    while let Some(row) = rows.next()? {
        let digest: String = row.get(1)?;
        let hash: String = row.get(2)?;
        let size: i64 = row.get(3)?;
        let snapshot = if matches!(digest.as_str(), "history" | "memory" | "setting") {
            history::snapshot(db, &digest, hash, size)?
        } else if digest.is_empty() {
            Snapshot::Encoding {
                hash,
                size,
                encoding: row.get(10)?,
            }
        } else if let Some(value) = row.get(4)? {
            Snapshot::Password {
                value,
                source: row.get(5)?,
                pin: row.get(6)?,
                disabled: row.get(7)?,
                count: row.get(8)?,
                last: row.get(9)?,
                link: (size >= 0).then_some((hash, size)),
            }
        } else {
            Snapshot::Removed { digest }
        };

        let cost = serde_json::to_vec(&snapshot)?.len() + 1;
        if reply.items.len() == BATCH || cost > left {
            if reply.items.is_empty() {
                return Err("shared record exceeds sync frame".into());
            }
            reply.more = true;
            break;
        }
        left -= cost;
        reply.items.push(snapshot);
        reply.cursor = row.get(0)?;
    }
    Ok(())
}

pub fn exchange(db: &mut Connection, req: &Request) -> Result<Response> {
    exchange_checked(db, req, settings::reject)
}

pub fn exchange_checked(
    db: &mut Connection,
    req: &Request,
    check: settings::Validator,
) -> Result<Response> {
    if req.version != VERSION
        || req.device.len() != 32
        || !req.device.bytes().all(|ch| ch.is_ascii_hexdigit())
        || req.cursor < 0
        || req.changes.len() > BATCH
    {
        return Err("invalid synchronization request".into());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let hub: String = tx.query_row("SELECT node FROM sz_state WHERE role='hub'", [], |r| {
        r.get(0)
    })?;
    if req.hub.as_ref().is_some_and(|id| id != &hub) || req.device == hub {
        return Err("sync endpoint identity changed".into());
    }
    compact(&tx)?;
    let mut ack: i64 = tx
        .query_row("SELECT ack FROM sz_peer WHERE node=?", [&req.device], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(0);
    for (seq, change) in &req.changes {
        if *seq <= ack {
            continue;
        }
        if *seq != ack + 1 {
            return Err("missing synchronization operation".into());
        }
        merge(&tx, change, req.cursor, &req.device, check)?;
        ack = *seq;
    }
    compact(&tx)?;
    tx.execute(
        "INSERT INTO sz_peer(node,ack,last_sync) VALUES(?,?,CURRENT_TIMESTAMP)
        ON CONFLICT(node) DO UPDATE SET ack=excluded.ack,last_sync=CURRENT_TIMESTAMP
        WHERE sz_peer.ack!=excluded.ack OR sz_peer.last_sync<=datetime('now','-30 seconds')",
        (&req.device, ack),
    )?;
    tx.execute("UPDATE sz_state SET last_sync=CURRENT_TIMESTAMP WHERE last_sync IS NULL OR last_sync<=datetime('now','-30 seconds')",[])?;
    let mut reply = Response {
        version: VERSION,
        hub,
        ack,
        cursor: req.cursor,
        more: req.more,
        items: vec![],
    };
    if !req.more {
        snapshots(&tx, &mut reply)?;
    }
    tx.commit()?;
    Ok(reply)
}

fn restore(db: &Connection, item: &Snapshot, check: settings::Validator) -> Result<()> {
    match item {
        Snapshot::History { uid, entry } => history::event(db, uid, entry.as_ref(), None)?,
        Snapshot::Memory { hash, size, entry } => {
            history::success(db, hash, *size, entry.as_ref(), None)?
        }
        Snapshot::Setting { name, value } => {
            settings::validate(name, value.as_deref(), check)?;
            settings::restore(db, name, value.as_deref())?;
        }
        Snapshot::Removed { digest } => {
            db.execute(
                "DELETE FROM passwords WHERE id IN (SELECT pid FROM sz_keys WHERE digest=?)",
                [digest],
            )?;
        }
        Snapshot::Password {
            value,
            source,
            pin,
            disabled,
            count,
            last,
            link: archive,
        } => {
            if !valid_stats(*count, last) {
                return Err("invalid success count".into());
            }
            db.execute("INSERT INTO passwords(value,source,pinned,disabled,success_count,last_success_at)
               VALUES(?,?,?,?,?,?) ON CONFLICT(value) DO UPDATE SET source=excluded.source,pinned=excluded.pinned,
               disabled=excluded.disabled,success_count=excluded.success_count,last_success_at=excluded.last_success_at,
               updated_at=CURRENT_TIMESTAMP",params![value,source,pin,disabled,count,last])?;
            index_password(db, value)?;
            if let Some((hash, size)) = archive {
                link(db, hash, *size, value)?;
            }
        }
        Snapshot::Encoding {
            hash,
            size,
            encoding: name,
        } => encoding(db, hash, *size, name)?,
    }
    Ok(())
}

pub fn accept(db: &mut Connection, req: &Request, reply: Response) -> Result<bool> {
    accept_checked(db, req, reply, settings::reject)
}

pub fn accept_checked(
    db: &mut Connection,
    req: &Request,
    reply: Response,
    check: settings::Validator,
) -> Result<bool> {
    if reply.version != VERSION
        || reply.hub.len() != 32
        || !reply.hub.bytes().all(|ch| ch.is_ascii_hexdigit())
        || reply.items.len() > BATCH
        || reply.ack < 0
        || req.hub.as_ref().is_some_and(|id| id != &reply.hub)
        || reply.cursor < req.cursor
        || req.changes.last().is_some_and(|(seq, _)| *seq != reply.ack)
    {
        return Err("invalid synchronization reply".into());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let passwords_only: bool = tx
        .query_row(
            "SELECT role='passwords' FROM sz_state WHERE role IN ('client','passwords')
         AND cursor=? AND node=? AND (hub IS NULL OR hub=?)",
            (req.cursor, &req.device, &reply.hub),
            |r| r.get(0),
        )
        .optional()?
        .ok_or("stale synchronization reply")?;
    if !req.changes.is_empty() {
        for (_, change) in &req.changes {
            if let Change::Add { value, .. } | Change::Seed { value, .. } = change {
                index_password(&tx, value)?;
            }
        }
        tx.execute("DELETE FROM sz_out WHERE seq<=?", [reply.ack])?;
    }
    // An edit made during the round trip must reach the hub before we
    // overwrite its local projection. Re-read this page from the old cursor.
    let dirty = pending(&tx)?;
    if !dirty && !reply.items.is_empty() {
        tx.execute("UPDATE sz_state SET applying=1", [])?;
        for mut item in reply.items {
            if passwords_only {
                // v2 hubs send a common feed. Discard unrelated projections,
                // including local provenance labels, but advance their cursor.
                match &mut item {
                    Snapshot::Password { source, .. } => *source = "shared".into(),
                    Snapshot::Removed { .. } => {}
                    _ => continue,
                }
            }
            restore(&tx, &item, check)?
        }
        tx.execute("UPDATE sz_state SET applying=0", [])?;
    }
    let cursor = if dirty { req.cursor } else { reply.cursor };
    tx.execute("UPDATE sz_state SET cursor=?1,hub=?2,last_sync=CURRENT_TIMESTAMP,last_error=NULL
        WHERE hub IS NULL OR cursor!=?1 OR last_error IS NOT NULL OR last_sync<=datetime('now','-30 seconds')", (cursor,reply.hub))?;
    tx.commit()?;
    Ok(dirty || reply.more)
}

pub fn interrupted(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE sz_state SET last_error='连接中断，等待 FileFlux 重试' WHERE last_error IS NULL",
        [],
    )?;
    Ok(())
}
