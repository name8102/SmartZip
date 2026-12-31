//! One immutable raw-name catalog per input. Decode by original index, not by
//! path, so duplicate names can be corrected independently and reversibly.
use super::*;
use smartzip_core::NameRules;
use smartzip_encoding::{Analysis, Choice, NameInput, NameTransform};
use std::collections::{BTreeMap, BTreeSet};

pub struct NameCatalog {
    input: ArchiveInput,
    versions: Vec<crate::write::Version>,
    entries: Vec<ZipName>,
    analysis: std::sync::OnceLock<Analysis>,
    id: String,
}

impl std::fmt::Debug for NameCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NameCatalog")
            .field("members", &self.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, serde::Serialize)]
pub struct NamePreview {
    pub index: u32,
    pub automatic: String,
    pub evidence: smartzip_encoding::Evidence,
    pub damage: smartzip_encoding::Damage,
    pub encoding: String,
    pub confidence: f32,
    /// None means the current rule cannot decode this item without loss.
    pub selected: Option<String>,
    pub candidates: Vec<Choice>,
    pub repairs: Vec<Choice>,
}

fn error(detail: impl Into<String>) -> SmartZipError {
    SmartZipError::BackendProtocolError {
        backend: "zip-names".into(),
        detail: detail.into(),
    }
}
fn analyze(entries: &[ZipName]) -> Analysis {
    Analysis::paths(entries.iter().map(|name| NameInput {
        raw: &name.raw_name,
        native: name.native_name(),
    }))
}

impl NameCatalog {
    pub fn open(input: &ArchiveInput) -> Result<Self> {
        let versions = stamps(input)?;
        let (entries, id) = read_index(input, &versions)?;
        let catalog = Self {
            input: input.clone(),
            versions,
            entries,
            analysis: Default::default(),
            id,
        };
        catalog.validate(input)?;
        Ok(catalog)
    }

    /// A caller's catalog is reusable only on its original authorized slice.
    /// Check this again after an interactive decision or credential retry.
    pub(crate) fn validate(&self, input: &ArchiveInput) -> Result<()> {
        if self.input != *input || self.versions != stamps(input)? {
            return Err(SmartZipError::StaleCatalog);
        }
        Ok(())
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn analysis(&self) -> &Analysis {
        self.analysis.get_or_init(|| analyze(&self.entries))
    }
    pub fn entry(&self, index: u32) -> Option<&ZipName> {
        self.entries.get(index as usize)
    }
    pub fn check(&self, rules: &NameRules) -> Result<()> {
        if rules.catalog_id.as_ref().is_some_and(|id| *id != self.id) {
            return Err(error("name rules belong to a different archive version"));
        }
        if !rules.valid_for(self.len()) {
            return Err(error("unknown codec or ZIP member index in name rules"));
        }
        Ok(())
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn raw(&self, index: u32) -> Option<&[u8]> {
        self.entries
            .get(index as usize)
            .map(|v| v.raw_name.as_slice())
    }
    pub fn automatic(&self, index: u32) -> Result<String> {
        self.name(index, &NameRules::default())
    }
    pub fn name(&self, index: u32, rules: &NameRules) -> Result<String> {
        if rules.catalog_id.as_ref().is_some_and(|id| *id != self.id) {
            return Err(error("name rules belong to a different archive version"));
        }
        let i = index as usize;
        let entry = self
            .entries
            .get(i)
            .ok_or_else(|| error("unknown ZIP member index"))?;
        rules
            .apply(index, &entry.raw_name, entry.native_name(), || {
                self.analysis().decode(
                    i,
                    NameInput {
                        raw: &entry.raw_name,
                        native: None,
                    },
                )
            })
            .ok_or_else(|| {
                error(format!(
                    "ZIP name at index {index} cannot be decoded or repaired losslessly"
                ))
            })
    }
    pub fn names(&self, rules: &NameRules) -> Result<Vec<String>> {
        self.check(rules)?;
        (0..self.len())
            .map(|i| self.name(i as u32, rules))
            .collect()
    }
    /// A single bad candidate does not erase the others. Coalesce identical
    /// strings (e.g. GBK and GB18030) to keep the chooser short.
    pub fn preview(
        &self,
        index: u32,
        rules: &NameRules,
        search: smartzip_encoding::Search<'_>,
    ) -> Result<NamePreview> {
        let automatic = self.automatic(index)?;
        let decision = self.analysis().decisions[index as usize];
        let raw = self.raw(index).unwrap();
        let mut candidates: Vec<Choice> = Vec::new();
        for &label in std::iter::once(&decision.encoding).chain(
            smartzip_encoding::CANDIDATES
                .iter()
                .filter(|&&name| name != decision.encoding),
        ) {
            let Some(name) = smartzip_encoding::decode_name(raw, label) else {
                continue;
            };
            let transform = NameTransform::Decode {
                encoding: label.into(),
            };
            if let Some(choice) = candidates.iter_mut().find(|c| c.name == name) {
                choice.aliases.push(transform);
            } else {
                candidates.push(Choice {
                    transform,
                    name,
                    aliases: Vec::new(),
                });
            }
        }
        let base = if rules.default.is_none() {
            Some(automatic.clone())
        } else {
            self.name(
                index,
                &NameRules {
                    default: rules.default.clone(),
                    ..Default::default()
                },
            )
            .ok()
        };
        let selected = if rules.overrides.contains_key(&index) {
            self.name(index, rules).ok()
        } else {
            base.clone()
        };
        let damage = base
            .as_deref()
            .map(smartzip_encoding::diagnose)
            .unwrap_or(smartzip_encoding::Damage::None);
        let repairs = base
            .as_deref()
            .map(|text| smartzip_encoding::repair_candidates(text, search))
            .unwrap_or_default();
        let encoding = if self.entries[index as usize].unicode_name.is_some() {
            "Unicode path"
        } else {
            decision.encoding
        };
        Ok(NamePreview {
            index,
            automatic,
            evidence: decision.evidence,
            damage,
            encoding: encoding.into(),
            confidence: decision.confidence,
            selected,
            candidates,
            repairs,
        })
    }

    /// Prefer one ambiguous item per codec, plus evenly spaced samples of
    /// non-ASCII paths. Avoid filling the chooser with identical duplicate names.
    pub fn representative(&self, limit: usize) -> Vec<u32> {
        representative(&self.entries, self.analysis(), limit)
    }
}

fn representative(entries: &[ZipName], analysis: &Analysis, limit: usize) -> Vec<u32> {
    if limit == 0 || entries.is_empty() {
        return Vec::new();
    }
    let mut groups = BTreeMap::new();
    let mut eligible = Vec::new();
    let mut seen = BTreeSet::new();
    let mut repair = None;
    for (i, (entry, d)) in entries.iter().zip(&analysis.decisions).enumerate() {
        let native = entry.native_name();
        if native.is_some_and(str::is_ascii) || !seen.insert((&entry.raw_name, native)) {
            continue;
        }
        if repair.is_none()
            && native
                .is_some_and(|v| smartzip_encoding::diagnose(v) != smartzip_encoding::Damage::None)
        {
            repair = Some(i);
        }
        eligible.push(i);
        let best = groups.entry(d.encoding).or_insert(i);
        if d.confidence < analysis.decisions[*best].confidence {
            *best = i
        }
    }
    if eligible.is_empty() {
        eligible.extend(0..entries.len())
    }
    let mut best: Vec<_> = groups.into_values().collect();
    best.sort_by(|a, b| {
        analysis.decisions[*a]
            .confidence
            .total_cmp(&analysis.decisions[*b].confidence)
    });
    let mut result = Vec::new();
    let mut used = BTreeSet::new();
    let n = limit.min(eligible.len());
    for i in repair
        .into_iter()
        .chain(best)
        .chain((0..n).map(|k| eligible[k * eligible.len() / n]))
        .chain(eligible.iter().copied())
    {
        if used.insert(i) {
            result.push(i as u32);
        }
        if result.len() == limit {
            break;
        }
    }
    result
}
