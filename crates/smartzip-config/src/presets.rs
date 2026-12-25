use crate::{compression::CompressionPreset, resolve::invalid, ResolvedConfig, SmartZipConfig};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io};

#[derive(Clone, Debug, PartialEq, Eq, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresetAction {
    Create,
    Extract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PresetGroup {
    #[default]
    Together,
    Separate,
    ByDirectory,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub action: PresetAction,
    /// A requirement, never key material. Hosts without an input channel
    /// must omit the preset rather than creating an unencrypted file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub encrypted: bool,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub overrides: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub compression: Option<CompressionPreset>,
    #[serde(default)]
    pub group: PresetGroup,
    #[serde(default)]
    pub template: Option<String>,
}

pub fn valid_preset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
}

impl Preset {
    pub fn create(label: &str, format: &str, level: Option<u8>) -> Self {
        Self {
            action: PresetAction::Create,
            encrypted: false,
            label: label.into(),
            compression: Some(CompressionPreset {
                format: format.into(),
                level,
                ..Default::default()
            }),
            overrides: Default::default(),
            group: PresetGroup::Together,
            template: None,
        }
    }
    pub fn extract(
        label: &str,
        overrides: impl IntoIterator<Item = (String, toml::Value)>,
    ) -> Self {
        Self {
            action: PresetAction::Extract,
            encrypted: false,
            label: label.into(),
            compression: None,
            overrides: overrides.into_iter().collect(),
            group: PresetGroup::Together,
            template: None,
        }
    }
    pub fn requires_password(&self) -> bool {
        self.encrypted
            || self
                .compression
                .as_ref()
                .is_some_and(|c| c.encrypt_headers == Some(true))
    }
    pub fn title<'a>(&'a self, name: &'a str) -> &'a str {
        if self.label.is_empty() {
            name
        } else {
            &self.label
        }
    }
    pub fn validate(&self, name: &str) -> io::Result<()> {
        if !valid_preset_name(name)
            || self.label.len() > 160
            || self.label.chars().any(char::is_control)
        {
            return Err(invalid("invalid preset name or label"));
        }
        match self.action {
            PresetAction::Create => {
                if self.requires_password()
                    && !self
                        .compression
                        .as_ref()
                        .and_then(|p| crate::compression::capabilities(&p.format))
                        .is_some_and(|c| c.encryption)
                {
                    return Err(invalid("this preset format cannot be encrypted"));
                }
                if !self.overrides.is_empty() {
                    return Err(invalid("extraction overrides in create preset"));
                }
                if self.template.as_ref().is_some_and(|t| {
                    t.contains(['/', '\\', ':'])
                        || t.chars().any(char::is_control)
                        || t.len() > 220
                        || t.is_empty()
                        || t == "."
                        || t == ".."
                }) {
                    return Err(invalid("preset template must be a relative filename"));
                }
                self.compression
                    .as_ref()
                    .ok_or_else(|| invalid("missing compression settings"))?
                    .validate()
            }
            PresetAction::Extract => {
                if self.encrypted
                    || self.compression.is_some()
                    || self.template.is_some()
                    || self.group != PresetGroup::Together
                {
                    return Err(invalid("invalid extraction preset"));
                }
                for (key, value) in &self.overrides {
                    if !key.starts_with("extraction.") || !crate::portable::allowed(key) {
                        return Err(invalid(format!("not an extraction preset field: {key}")));
                    }
                    crate::portable::check_leaf(key, value.clone())?;
                }
                Ok(())
            }
        }
    }
}

impl SmartZipConfig {
    pub fn available_presets(&self) -> BTreeMap<String, Preset> {
        let mut items = BTreeMap::from([
            ("zip".to_owned(), Preset::create("通用 ZIP", "zip", Some(5))),
            (
                "small".to_owned(),
                Preset::create("高压缩 7z", "7z", Some(7)),
            ),
            (
                "fast".to_owned(),
                Preset::create("快速 TAR.ZST", "tar.zst", Some(3)),
            ),
            (
                "smart".to_owned(),
                Preset::extract(
                    "智能解压",
                    [
                        ("extraction.output.layout".into(), "smart".into()),
                        ("extraction.recursion.enabled".into(), true.into()),
                    ],
                ),
            ),
            (
                "raw".to_owned(),
                Preset::extract(
                    "原样解压",
                    [
                        ("extraction.output.layout".into(), "raw".into()),
                        ("extraction.recursion.enabled".into(), false.into()),
                    ],
                ),
            ),
        ]);
        items.extend(self.presets.clone());
        items
    }
}

impl ResolvedConfig {
    /// Defaults and file settings are already resolved. Explicit action
    /// arguments must be applied only after this layer.
    pub fn apply_preset(&mut self, name: &str, action: PresetAction) -> io::Result<Preset> {
        let Some(item) = self.values.available_presets().remove(name) else {
            return Err(invalid(format!("unknown preset: {name}")));
        };
        if item.action != action {
            return Err(invalid("preset does not match this action"));
        }
        if !item.overrides.is_empty() {
            let changes = item
                .overrides
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>();
            self.apply(&changes)?;
            for (key, _) in changes {
                self.origins.insert(key, format!("preset:{name}"));
            }
        }
        Ok(item)
    }
}
