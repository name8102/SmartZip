//! Per-key changes to the portable subset of a local configuration file.
//! SQLite tracks an observed baseline and durable intended disk changes;
//! the host validates keys, serializes TOML and performs the atomic file write.
use super::{Change, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};

pub type Values = BTreeMap<String, String>;
pub type Changes = BTreeMap<String, Option<String>>;
pub type Validator = fn(&str, Option<&str>) -> std::io::Result<()>;

pub(super) fn reject(_: &str, _: Option<&str>) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "portable settings validator required",
    ))
}

pub(super) fn validate(name: &str, value: Option<&str>, check: Validator) -> Result<()> {
    if name.is_empty() || name.len() > 256 || value.is_some_and(|v| v.len() > 128 * 1024) {
        return Err("invalid portable setting size".into());
    }
    check(name, value).map_err(|_| "invalid portable setting")?;
    Ok(())
}

fn observed(db: &Connection) -> rusqlite::Result<Values> {
    let mut stmt = db.prepare("SELECT name,value FROM sz_observed")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// Current shared preset literals, without tombstones or unrelated settings.
/// The host must deserialize and validate these just like local configuration.
pub fn shared_presets(db: &Connection) -> rusqlite::Result<Values> {
    if !super::configured(db)? {
        return Ok(Values::new());
    }
    let mut stmt = db.prepare(
        "SELECT substr(name,9),value FROM sz_settings WHERE name GLOB 'presets.?*' AND value IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

pub fn pending(db: &Connection) -> rusqlite::Result<Changes> {
    let mut stmt = db.prepare("SELECT name,value FROM sz_settings WHERE applying=1")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

fn remember(db: &Connection, name: &str, value: Option<&str>) -> rusqlite::Result<()> {
    if let Some(value) = value {
        db.execute(
            "INSERT OR REPLACE INTO sz_observed VALUES(?,?)",
            (name, value),
        )?;
    } else {
        db.execute("DELETE FROM sz_observed WHERE name=?", [name])?;
    }
    Ok(())
}

/// Call before each exchange and again before accepting its response. An
/// edit during network I/O wins over an unapplied snapshot of the same key.
pub fn observe(db: &mut Connection, actual: &Values, check: Validator) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let initial: bool = tx.query_row(
        "SELECT NOT watched FROM sz_state WHERE role='client'",
        [],
        |r| r.get(0),
    )?;
    let baseline = observed(&tx)?;
    let projected = pending(&tx)?;
    for name in actual
        .keys()
        .chain(baseline.keys())
        .chain(projected.keys())
        .collect::<BTreeSet<_>>()
    {
        let current = actual.get(name);
        let intended = projected.get(name);
        if intended.is_some_and(|value| value.as_ref() == current) {
            // Process stopped after a successful file replace but before confirm.
            tx.execute("UPDATE sz_settings SET applying=0 WHERE name=?", [name])?;
            remember(&tx, name, current.map(String::as_str))?;
        } else if baseline.get(name) != current && !(initial && intended.is_some()) {
            validate(name, current.map(String::as_str), check)?;
            let change = Change::Setting {
                name: name.clone(),
                value: current.cloned(),
                seed: initial,
            };
            tx.execute(
                "INSERT INTO sz_out(payload) VALUES(?)",
                [serde_json::to_string(&change)?],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO sz_settings(name,value,applying) VALUES(?,?,0)",
                (name, current),
            )?;
            remember(&tx, name, current.map(String::as_str))?;
        }
    }
    if initial {
        tx.execute("UPDATE sz_state SET watched=1", [])?;
    }
    tx.commit()?;
    Ok(())
}

/// Acknowledge only the exact projection that was durably written. Conflicting
/// file edits are observed on the next pass rather than marked as synchronized.
pub fn confirm(db: &mut Connection, applied: &Changes) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (name, value) in applied {
        if tx.execute(
            "UPDATE sz_settings SET applying=0 WHERE name=? AND applying=1 AND value IS ?",
            (name, value),
        )? == 1
        {
            remember(&tx, name, value.as_deref())?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn set_error(db: &Connection, failed: bool) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE sz_state SET config_error=?1 WHERE config_error!=?1",
        [failed],
    )?;
    Ok(())
}

pub(super) fn merge(db: &Connection, name: &str, value: Option<&str>, seed: bool) -> Result<()> {
    if seed
        && db
            .query_row("SELECT 1 FROM sz_settings WHERE name=?", [name], |_| Ok(()))
            .optional()?
            .is_some()
    {
        return Ok(());
    }
    db.execute(
        "INSERT OR REPLACE INTO sz_settings(name,value) VALUES(?,?)",
        (name, value),
    )?;
    db.execute(
        "INSERT OR REPLACE INTO sz_feed(digest,hash,bytes) VALUES('setting',?,-3)",
        [name],
    )?;
    Ok(())
}

pub(super) fn restore(db: &Connection, name: &str, value: Option<&str>) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO sz_settings(name,value,applying) VALUES(?,?,1)",
        (name, value),
    )?;
    Ok(())
}
