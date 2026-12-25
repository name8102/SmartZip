//! The synchronization boundary is an explicit schema, not "config minus
//! secrets". Newly introduced host settings are local until added here.
use crate::{resolve::invalid, Preset, ResolvedConfig};
use std::{collections::BTreeMap, io, path::Path};
const FIELDS: &[&str] = &[
    "extraction.on_error",
    "extraction.recursion.enabled",
    "extraction.recursion.extract_business_containers",
    "extraction.recursion.keep_extensions",
    "extraction.recursion.max_depth",
    "extraction.embedded.root",
    "extraction.embedded.nested",
    "extraction.volumes.auto_discover",
    "extraction.encoding.mode",
    "extraction.encoding.on_suspicious",
    "extraction.output.layout",
    "extraction.output.single_root_name",
    "extraction.output.on_conflict",
    "extraction.output.incremental",
    "extraction.output.independent",
    "extraction.output.reject_links",
    "extraction.reuse.history",
    "extraction.reuse.password_hint",
    "extraction.reuse.encoding_hint",
    "extraction.cleanup.nested_archives",
    "extraction.cleanup.sources",
    "extraction.cleanup.system_files",
    "extraction.cleanup.empty_directories",
    "extraction.cleanup.patterns",
    "passwords.save_success",
    "passwords.record_statistics",
    "interaction.mode",
];
pub fn allowed(key: &str) -> bool {
    FIELDS.contains(&key)
}
pub(crate) fn check_leaf(key: &str, value: toml::Value) -> io::Result<()> {
    if !allowed(key) {
        return Err(invalid("nonportable configuration field"));
    }
    if key == "extraction.cleanup.patterns"
        && value.as_array().is_some_and(|patterns| {
            patterns.iter().any(|v| {
                v.as_str().is_none_or(|p| {
                    p.is_empty()
                        || p.len() > 1024
                        || p.starts_with('/')
                        || p.contains([':', '\\', '\0'])
                        || p.split('/').any(|part| part == "..")
                })
            })
        })
    {
        return Err(invalid("cleanup patterns must be relative to the archive"));
    }
    if key == "extraction.recursion.keep_extensions"
        && value.as_array().is_some_and(|v| {
            v.iter().any(|ext| {
                ext.as_str()
                    .is_none_or(|x| x.contains(['/', '\\', ':', '\0']) || x.len() > 64)
            })
        })
    {
        return Err(invalid("invalid extension filter"));
    }
    ResolvedConfig::load(None)?.apply(&[(key.into(), value)])
}

pub fn validate(key: &str, value: Option<&str>) -> io::Result<()> {
    let preset = key.strip_prefix("presets.");
    if !allowed(key) && !preset.is_some_and(crate::valid_preset_name) {
        return Err(invalid("nonportable configuration field"));
    }
    let Some(value) = value else { return Ok(()) };
    if value.len() > 65536 {
        return Err(invalid("configuration item is too large"));
    }
    let mut doc = toml::from_str::<toml::Table>(&format!("v = {value}"))
        .map_err(|_| invalid("invalid portable TOML"))?;
    if doc.len() != 1 {
        return Err(invalid("expected one configuration value"));
    }
    let value = doc.remove("v").ok_or_else(|| invalid("missing value"))?;
    if let Some(name) = preset {
        let p: Preset = value
            .try_into()
            .map_err(|_| invalid("invalid portable preset"))?;
        p.validate(name)
    } else {
        check_leaf(key, value)
    }
}

pub fn read(path: &Path) -> io::Result<BTreeMap<String, String>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    let config: crate::SmartZipConfig =
        toml::from_str(&raw).map_err(|_| invalid("invalid configuration"))?;
    config.validate()?;
    let doc: toml::Value = toml::from_str(&raw).map_err(invalid)?;
    let mut map = BTreeMap::new();
    for &key in FIELDS {
        if let Some(value) = crate::value_at(&doc, key) {
            map.insert(key.into(), value.to_string());
        }
    }
    for (name, preset) in config.presets {
        let value = toml::Value::try_from(preset).map_err(invalid)?.to_string();
        map.insert(format!("presets.{name}"), value);
    }
    for (key, value) in &map {
        validate(key, Some(value))?
    }
    Ok(map)
}

pub fn apply(path: &Path, changes: &BTreeMap<String, Option<String>>) -> io::Result<()> {
    for (key, value) in changes {
        validate(key, value.as_deref())?
    }
    if changes.is_empty() {
        return Ok(());
    }
    if !path.try_exists()? {
        if changes.values().all(Option::is_none) {
            return Ok(());
        }
        crate::init_config(path, false)?;
    }
    let edits = changes
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect::<Vec<_>>();
    crate::edit_config_fields(path, &edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_does_not_export_or_replace_local_fields() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.toml");
        let b = d.path().join("b.toml");
        std::fs::write(
            &a,
            r#"
[state]
database = "/a/db"
[limits]
max_files = 123
[extraction.output]
directory = "/tmp"
layout = "smart"
[presets."快"]
action = "create"
compression = {format="zip",level=1}
[presets.raw2]
action = "extract"
overrides = {"extraction.output.layout"="raw"}
"#,
        )
        .unwrap();
        std::fs::write(&b, "# local\n[state]\ndatabase = '/b/db'\n").unwrap();
        let values = read(&a).unwrap();
        assert_eq!(values.len(), 3);
        assert!(!format!("{values:?}").contains("/tmp"));
        apply(
            &b,
            &values
                .iter()
                .map(|(k, v)| (k.clone(), Some(v.clone())))
                .collect(),
        )
        .unwrap();
        assert_eq!(read(&b).unwrap(), values);
        let text = std::fs::read_to_string(&b).unwrap();
        assert!(text.contains("/b/db") && text.contains("# local"));
        let mut r = ResolvedConfig::load(Some(&b)).unwrap();
        r.apply_preset("raw2", crate::PresetAction::Extract)
            .unwrap();
        assert_eq!(r.values.extraction.output.layout, crate::Layout::Raw);
        r.apply(&[("extraction.output.layout".into(), "smart".into())])
            .unwrap();
        assert_eq!(r.values.extraction.output.layout, crate::Layout::Smart);
        apply(&b, &BTreeMap::from([("presets.快".into(), None)])).unwrap();
        assert_eq!(read(&b).unwrap().len(), 2);
    }
    #[test]
    fn rejects_unknown_local_and_hidden_fields_atomically() {
        for (key, v) in [
            ("limits.max_files", "2"),
            ("backends.auto_discover", "true"),
            ("extraction.output.directory", "'/tmp'"),
            ("extraction.output.layout", "'smart'\nother=1"),
            (
                "presets.bad",
                "{action='create', compression={format='zip',password='private'}}",
            ),
            (
                "presets.bad",
                "{action='extract', overrides={'state.database'='bad'}}",
            ),
            (
                "presets.bad",
                "{action='create', compression={format='zip',include=['/home/other']}}",
            ),
            ("presets.a.b", "{action='extract'}"),
        ] {
            assert!(validate(key, Some(v)).is_err(), "{key}")
        }
    }
}
