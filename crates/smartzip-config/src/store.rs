use crate::{resolve::invalid, SmartZipConfig};
use std::{
    io::{self, Write},
    path::Path,
};
use toml_edit::{DocumentMut, Item, TableLike};

fn editable(path: &Path) -> io::Result<std::fs::Metadata> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.permissions().readonly()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "managed, linked, or read-only configuration: {}",
                path.display()
            ),
        ));
    }
    Ok(metadata)
}

fn write_atomic(path: &Path, original: Option<&str>, contents: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let lock_path = path.with_extension("toml.lock");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.try_lock().map_err(io::Error::from)?;
    let permissions = if original.is_some() {
        Some(editable(path)?.permissions())
    } else {
        None
    };
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    if let Some(permissions) = permissions {
        temp.as_file().set_permissions(permissions)?;
    }
    temp.write_all(contents.as_bytes())?;
    temp.as_file().sync_all()?;
    if let Some(original) = original {
        if std::fs::read_to_string(path)? != original {
            return Err(invalid("configuration changed while editing; retry"));
        }
        temp.persist(path).map_err(|e| e.error)?;
    } else {
        temp.persist_noclobber(path).map_err(|e| e.error)?;
    }
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn init_config(path: &Path, full: bool) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let text = if full {
        format!(
            "# SmartZip defaults v{}.\n{}",
            crate::DEFAULTS_VERSION,
            toml::to_string_pretty(&SmartZipConfig::default()).map_err(invalid)?
        )
    } else {
        format!("# Omitted fields inherit current defaults.\nschema_version = {}\ndefaults_version = {}\n", crate::SCHEMA_VERSION, crate::DEFAULTS_VERSION)
    };
    write_atomic(path, None, &text)
}

pub fn edit_config(path: &Path, key: &str, value: Option<&str>) -> io::Result<()> {
    edit_config_fields(path, &[(key.to_owned(), value.map(str::to_owned))])
}

/// Apply related TOML field changes together, validating only the final configuration.
/// `None` removes a field so it inherits its default. The file must already exist.
/// Failed edits leave the file untouched; comments and unrelated fields are preserved.
pub fn edit_config_fields(path: &Path, patches: &[(String, Option<String>)]) -> io::Result<()> {
    let original = std::fs::read_to_string(path)?;
    let mut doc = original.parse::<DocumentMut>().map_err(invalid)?;
    let defaults = toml::Value::try_from(SmartZipConfig::default()).map_err(invalid)?;
    let mut seen = std::collections::HashSet::new();
    for (key, value) in patches {
        let key = key.as_str();
        if !seen.insert(key) {
            return Err(invalid(format!("duplicate editable key: {key}")));
        }
        if key == "schema_version" || key == "defaults_version" {
            return Err(invalid(
                "version fields cannot be edited with config set/unset",
            ));
        }
        if crate::value_at(&defaults, key).is_none()
            && !key
                .strip_prefix("presets.")
                .is_some_and(crate::valid_preset_name)
            && ![
                "state.database",
                "extraction.output.directory",
                "extraction.recursion.max_depth",
            ]
            .contains(&key)
        {
            return Err(invalid(format!("unknown editable key: {key}")));
        }
        let keys: Vec<_> = key.split('.').collect();
        let mut table: &mut dyn TableLike = doc.as_table_mut();
        for part in &keys[..keys.len() - 1] {
            if !table.contains_key(part) {
                table.insert(part, Item::Table(toml_edit::Table::new()));
            }
            table = table
                .get_mut(part)
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| invalid(format!("not a table: {part}")))?;
        }
        let leaf = keys[keys.len() - 1];
        if let Some(value) = value {
            let parsed = format!("value = {value}")
                .parse::<DocumentMut>()
                .map_err(invalid)?;
            let mut item = parsed["value"].clone();
            if let (Some(old), Some(new)) = (
                table.get(leaf).and_then(Item::as_value),
                item.as_value_mut(),
            ) {
                *new.decor_mut() = old.decor().clone();
            }
            table.insert(leaf, item);
        } else {
            table.remove(leaf);
        }
    }
    if doc.get("defaults_version").and_then(Item::as_integer) == Some(1) {
        let previous = doc["defaults_version"].as_value().unwrap().decor().clone();
        doc["defaults_version"] = toml_edit::value(i64::from(crate::DEFAULTS_VERSION));
        *doc["defaults_version"].as_value_mut().unwrap().decor_mut() = previous;
    }
    let content = doc.to_string();
    let config: SmartZipConfig = toml::from_str(&content).map_err(invalid)?;
    config.validate()?;
    write_atomic(path, Some(&original), &content)
}
