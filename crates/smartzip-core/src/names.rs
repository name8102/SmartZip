//! Rules use an archive's original indices, never the sort order of a view.
use serde::{Deserialize, Serialize};
use smartzip_encoding::{decode_name, repair, supported, NameTransform};
use std::collections::BTreeMap;

#[derive(Default, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NameRules {
    /// Bound by the archive adapter when persisting an index-scoped view.
    pub catalog_id: Option<String>,
    /// Legacy names only; trusted Unicode and ASCII names stay untouched.
    pub default: Option<String>,
    /// Keyed by original index, never display order or a possibly duplicated name.
    pub overrides: BTreeMap<u32, NameTransform>,
}

impl NameRules {
    pub fn is_auto(&self) -> bool {
        self.default.is_none() && self.overrides.is_empty() && self.catalog_id.is_none()
    }
    pub fn valid_for(&self, count: usize) -> bool {
        self.default.as_deref().is_none_or(supported)
            && self.overrides.iter().all(|(&i, t)| {
                (i as usize) < count
                    && match t {
                        NameTransform::Decode { encoding } => supported(encoding),
                        NameTransform::Repair { from, to } => supported(from) && supported(to),
                    }
            })
    }
    pub fn apply(
        &self,
        index: u32,
        raw: &[u8],
        native: Option<&str>,
        automatic: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let change = self.overrides.get(&index);
        if let Some(NameTransform::Decode { encoding }) = change {
            return decode_name(raw, encoding);
        }
        let value = match native {
            Some(name) => name.to_owned(),
            None => match &self.default {
                Some(codec) => decode_name(raw, codec)?,
                None => automatic()?,
            },
        };
        if let Some(NameTransform::Repair { from, to }) = change {
            repair(&value, from, to)
        } else {
            Some(value)
        }
    }
}
