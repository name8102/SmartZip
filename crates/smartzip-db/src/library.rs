//! Small version-independent management surface; never expose SQL or the
//! private queue to consumers. Values in this API are exact, not lines.
use crate::{
    bridge::{self, Result},
    password::{NewPassword, PasswordRepository},
};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Op {
    List,
    Archives,
    Status,
    Add,
    Import,
    Edit,
    Pin,
    Unpin,
    Enable,
    Disable,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    op: Op,
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: i64,
    limit: Option<u32>,
    disabled: Option<bool>,
    password_id: Option<i64>,
    source: Option<String>,
    value: Option<String>,
    values: Option<Vec<String>>,
    ids: Option<Vec<i64>>,
    id: Option<i64>,
}

pub fn status(db: &Connection) -> Result<Value> {
    let (passwords, archives): (i64, i64) = db.query_row(
        "SELECT (SELECT count(*) FROM passwords),(SELECT count(*) FROM known_archives)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut result = json!({"ok":true,"passwords":passwords,"archives":archives,"device_id":null,"revision":0,
        "pending":0,"last_sync_at":null,"last_error":null,"role":null,"peers":[],"online":false});
    if bridge::configured(db)? {
        db.query_row("SELECT node,role,last_sync,coalesce(last_error,CASE WHEN config_error=1 THEN '配置同步暂缓，请检查配置文件和写入权限' END),(SELECT count(*) FROM sz_out),
               CASE WHEN role='hub' THEN coalesce((SELECT max(seq) FROM sz_feed),0) ELSE cursor END,
               coalesce(last_sync>datetime('now','-90 seconds') AND last_error IS NULL,0) FROM sz_state",[],|r|{
            for (index,key) in ["device_id","role","last_sync_at","last_error"].iter().enumerate(){
                result[key]=json!(r.get::<_,Option<String>>(index)?)
            }
            result["pending"]=json!(r.get::<_,i64>(4)?);
            result["revision"]=json!(r.get::<_,i64>(5)?);
            result["online"]=json!(r.get::<_,bool>(6)?);
            Ok(())
        })?;
        let peers = db
            .prepare("SELECT node,last_sync FROM sz_peer ORDER BY last_sync DESC")?
            .query_map([], |r| {
                Ok(json!({"device_id":r.get::<_,String>(0)?,"last_sync_at":r.get::<_,String>(1)?}))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        result["peers"] = json!(peers);
    }
    Ok(result)
}

fn list(db: &Connection, input: Input) -> Result<Value> {
    let limit = input.limit.unwrap_or(100);
    if !(1..=1000).contains(&limit) || input.offset < 0 {
        return Err("invalid page".into());
    }
    let tx = db.unchecked_transaction()?;
    let q = &input.q;
    let mut rows = vec![];
    let total: i64;
    if matches!(input.op, Op::List) {
        let filter="FROM passwords p WHERE (?1 IS NULL OR disabled=?1)
            AND (?2='' OR instr(lower(value),lower(?2))>0 OR instr(lower(source),lower(?2))>0 OR CAST(id AS TEXT)=?2)";
        total = tx.query_row(
            &format!("SELECT count(*) {filter}"),
            (input.disabled, q),
            |r| r.get(0),
        )?;
        let mut stmt=tx.prepare(&format!("SELECT id,value,source,pinned,disabled,success_count,last_success_at,
             (SELECT count(*) FROM archive_passwords WHERE password_id=p.id) {filter}
             ORDER BY pinned DESC,success_count DESC,coalesce(last_success_at,'') DESC,id LIMIT ?3 OFFSET ?4"))?;
        let mut page = stmt.query((input.disabled, q, limit, input.offset))?;
        while let Some(r) = page.next()? {
            rows.push(json!({"id":r.get::<_,i64>(0)?,"value":r.get::<_,String>(1)?,"source":r.get::<_,String>(2)?,
                "pinned":r.get::<_,bool>(3)?,"disabled":r.get::<_,bool>(4)?,"success_count":r.get::<_,i64>(5)?,
                "last_success_at":r.get::<_,Option<String>>(6)?,"archives":r.get::<_,i64>(7)?}));
        }
    } else {
        let related =
            "FROM archive_passwords p WHERE p.sample_hash=a.sample_hash AND p.size=a.size";
        let filter=format!("FROM known_archives a WHERE (?1 IS NULL OR EXISTS(SELECT 1 {related} AND password_id=?1))
           AND (?2='' OR instr(lower(sample_hash),lower(?2))>0 OR instr(lower(confirmed_encoding),lower(?2))>0)");
        total = tx.query_row(
            &format!("SELECT count(*) {filter}"),
            (input.password_id, q),
            |r| r.get(0),
        )?;
        let mut stmt=tx.prepare(&format!("SELECT sample_hash,size,confirmed_encoding,
            (SELECT json_group_array(password_id) {related}) {filter} ORDER BY a.rowid DESC LIMIT ?3 OFFSET ?4"))?;
        let mut page = stmt.query((input.password_id, q, limit, input.offset))?;
        while let Some(r) = page.next()? {
            rows.push(json!({"sample_hash":r.get::<_,String>(0)?,"size":r.get::<_,i64>(1)?,
                "confirmed_encoding":r.get::<_,Option<String>>(2)?,"password_ids":serde_json::from_str::<Vec<i64>>(r.get_ref(3)?.as_str()?)?}));
        }
    }
    Ok(json!({"ok":true,"total":total,"items":rows}))
}

fn valid_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16384 && !value.contains(['\r', '\n', '\0'])
}

/// Success evidence belongs to the old value; a correction is a new
/// candidate, not a rename of the previously verified password.
pub fn edit(db: &Connection, id: i64, value: &str, source: Option<&str>) -> Result<()> {
    if !valid_value(value) || source.is_some_and(|s| s.len() > 512) {
        return Err("invalid password or source".into());
    }
    let tx = db.unchecked_transaction()?;
    let record = PasswordRepository::new(&tx)
        .get_by_id(id)?
        .ok_or("password no longer exists")?;
    let source = source.unwrap_or(&record.source);
    if value == record.value {
        tx.execute(
            "UPDATE passwords SET source=?,updated_at=CURRENT_TIMESTAMP WHERE id=?",
            (source, id),
        )?;
    } else {
        tx.execute("DELETE FROM passwords WHERE id=?", [id])?;
        tx.execute(
            "INSERT INTO passwords(value,source,pinned,disabled) VALUES(?,?,?,?)",
            (value, source, record.pinned, record.disabled),
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn execute(db: &Connection, request: &[u8]) -> Result<Value> {
    let input: Input = serde_json::from_slice(request).map_err(|_| "invalid library request")?;
    match input.op {
        Op::Status => return status(db),
        Op::Edit => {
            edit(
                db,
                input.id.ok_or("missing id")?,
                input.value.as_deref().ok_or("missing value")?,
                input.source.as_deref(),
            )?;
            return Ok(json!({"ok":true,"count":1}));
        }
        Op::List | Op::Archives => return list(db, input),
        _ => (),
    }
    let tx = db.unchecked_transaction()?;
    let mut count = 0;
    if matches!(input.op, Op::Add | Op::Import) {
        let adding = matches!(input.op, Op::Add);
        let source = input
            .source
            .as_deref()
            .unwrap_or(if adding { "manual" } else { "import" });
        let values = if adding {
            vec![input.value.ok_or("missing password")?]
        } else {
            input.values.ok_or("missing values")?
        };
        if source.len() > 512 || values.is_empty() {
            return Err("invalid import".into());
        }
        let repo = PasswordRepository::new(&tx);
        for value in values {
            if !valid_value(&value) {
                return Err("invalid password".into());
            }
            repo.upsert(NewPassword {
                value: &value,
                source,
                pinned: false,
            })?;
            count += 1;
        }
    } else {
        let ids = input.ids.ok_or("missing ids")?;
        if ids.is_empty() {
            return Err("missing ids".into());
        }
        let sql = match input.op {
            Op::Pin => "UPDATE passwords SET pinned=1,updated_at=CURRENT_TIMESTAMP WHERE id=?",
            Op::Unpin => "UPDATE passwords SET pinned=0,updated_at=CURRENT_TIMESTAMP WHERE id=?",
            Op::Enable => "UPDATE passwords SET disabled=0,updated_at=CURRENT_TIMESTAMP WHERE id=?",
            Op::Disable => {
                "UPDATE passwords SET disabled=1,updated_at=CURRENT_TIMESTAMP WHERE id=?"
            }
            Op::Delete => "DELETE FROM passwords WHERE id=?",
            _ => unreachable!(),
        };
        let mut stmt = tx.prepare(sql)?;
        for id in ids {
            count += stmt.execute(params![id])?;
        }
    }
    tx.commit()?;
    Ok(json!({"ok":true,"count":count}))
}
