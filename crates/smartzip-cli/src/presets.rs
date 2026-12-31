use super::Command;
use smartzip_config::{Preset, ResolvedConfig};
use std::{collections::BTreeMap, io::Read, path::Path};

/// The hub has no host config projection. Read only its current non-deleted
/// presets; do not initialize, migrate or write a database from a listing.
pub(super) fn shared(
    command: &Command,
    path: &Path,
    shared_db: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let Command::Presets { json, .. } = command else {
        unreachable!()
    };
    let mut config = ResolvedConfig::load(None)?;
    if shared_db || path.try_exists()? {
        let db = if shared_db {
            smartzip_db::SmartZipDb::open_shared(path, true)?
        } else {
            smartzip_db::SmartZipDb::open_read_only(path)?
        };
        let values = smartzip_db::bridge::settings::shared_presets(db.connection())?;
        for (name, literal) in values {
            smartzip_config::portable::validate(&format!("presets.{name}"), Some(&literal))?;
            let mut doc = toml::from_str::<toml::Table>(&format!("v = {literal}"))
                .map_err(|_| "invalid shared preset")?;
            let preset: Preset = doc
                .remove("v")
                .ok_or("missing shared preset")?
                .try_into()
                .map_err(|_| "invalid shared preset")?;
            config.values.presets.insert(name, preset);
        }
    }
    list(&config, *json, false)
}

pub(super) fn run(
    command: &Command,
    resolved: &ResolvedConfig,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let Command::Presets {
        json, put, remove, ..
    } = command
    else {
        unreachable!()
    };
    let mut changes = BTreeMap::new();
    if let Some(name) = put {
        let mut raw = vec![];
        std::io::stdin().take(65537).read_to_end(&mut raw)?;
        if raw.len() > 65536 {
            return Err("preset is too large".into());
        }
        let preset: Preset =
            serde_json::from_slice(&raw).map_err(|_| "expected one JSON preset on stdin")?;
        preset.validate(name)?;
        if let Some(compression) = &preset.compression {
            smartzip_archive::write::WriteOptions::from_preset(serde_json::to_value(compression)?)?;
        }
        changes.insert(
            format!("presets.{name}"),
            Some(toml::Value::try_from(preset)?.to_string()),
        );
    }
    if let Some(name) = remove {
        if !resolved.values.presets.contains_key(name) {
            return Err("no stored preset with this name".into());
        }
        changes.insert(format!("presets.{name}"), None);
    }
    let fresh;
    let config = if !changes.is_empty() {
        smartzip_config::portable::apply(path, &changes)?;
        fresh = ResolvedConfig::load(Some(path))?;
        &fresh
    } else {
        resolved
    };
    list(config, *json, true)
}

fn list(
    config: &ResolvedConfig,
    json: bool,
    local: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let all = config.values.available_presets();
    if json {
        let items=all.into_iter().map(|(name,p)|serde_json::json!({"name":name,"label":p.title(&name),"action":p.action,"builtin":!config.values.presets.contains_key(&name),"settings":p})).collect::<Vec<_>>();
        let mut output = serde_json::json!({"schema_version":1,"presets":items});
        if local {
            output["quick_actions"] =
                serde_json::json!(smartzip_platform::system_integration::quick_actions().ok());
        }
        println!("{output}");
    } else {
        for (name, p) in all {
            println!("{name}\t{:?}\t{}", p.action, p.title(&name));
        }
    }
    Ok(())
}
