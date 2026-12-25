//! One immutable raw-name catalog per input. Decode by original index, not by
//! path, so duplicate names can be corrected independently and reversibly.
use super::*;
use smartzip_encoding::{Analysis, Choice, NameInput, NameRules, NameTransform};
use std::collections::{BTreeMap, BTreeSet};

pub struct NameCatalog {
    entries: Vec<ZipName>,
    analysis: Analysis,
}

#[derive(Debug, serde::Serialize)]
pub struct NamePreview {
    pub index: u32,
    pub automatic: String,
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
    Analysis::new(entries.iter().map(|name| NameInput {
        raw: &name.raw_name,
        native: name.native_name(),
    }))
}

impl NameCatalog {
    pub fn open(input: &ArchiveInput) -> Result<Self> {
        Ok(Self::from_entries(read(input)?))
    }
    pub fn from_entries(entries: Vec<ZipName>) -> Self {
        let analysis = analyze(&entries);
        Self { entries, analysis }
    }
    pub fn analysis(&self) -> &Analysis {
        &self.analysis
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
        let i = index as usize;
        let entry = self
            .entries
            .get(i)
            .ok_or_else(|| error("unknown ZIP member index"))?;
        rules
            .apply(
                index,
                &entry.raw_name,
                entry.native_name(),
                self.analysis.decisions[i].encoding,
            )
            .ok_or_else(|| {
                error(format!(
                    "ZIP name at index {index} cannot be decoded or repaired losslessly"
                ))
            })
    }
    pub fn names(&self, rules: &NameRules) -> Result<Vec<String>> {
        if !rules.valid_for(self.len()) {
            return Err(error("unknown codec or ZIP member index in name rules"));
        }
        (0..self.len())
            .map(|i| self.name(i as u32, rules))
            .collect()
    }
    /// A single bad candidate does not erase the others. Coalesce identical
    /// strings (e.g. GBK and GB18030) to keep the chooser short.
    pub fn preview(&self, index: u32, rules: &NameRules) -> Result<NamePreview> {
        let automatic = self.automatic(index)?;
        let decision = self.analysis.decisions[index as usize];
        let raw = self.raw(index).unwrap();
        let mut candidates = Vec::new();
        for &label in std::iter::once(&decision.encoding).chain(smartzip_encoding::CANDIDATES) {
            let Some(name) = smartzip_encoding::decode_name(raw, label) else {
                continue;
            };
            if candidates.iter().any(|v: &Choice| v.name == name) {
                continue;
            }
            candidates.push(Choice {
                transform: NameTransform::Decode {
                    encoding: label.into(),
                },
                name,
            });
        }
        let selected = self.name(index, rules).ok();
        let base = if rules.overrides.contains_key(&index) {
            self.name(
                index,
                &NameRules {
                    default: rules.default.clone(),
                    ..Default::default()
                },
            )
            .ok()
        } else {
            selected.clone()
        };
        let repairs = base
            .as_deref()
            .map(smartzip_encoding::repairs)
            .unwrap_or_default();
        let encoding = if self.entries[index as usize].unicode_name.is_some() {
            "Unicode path"
        } else {
            decision.encoding
        };
        Ok(NamePreview {
            index,
            automatic,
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
        representative(&self.entries, &self.analysis, limit)
    }
}

pub fn assess(entries: &[ZipName], limit: usize) -> (Analysis, Vec<u32>) {
    let analysis = analyze(entries);
    let indices = representative(entries, &analysis, limit);
    (analysis, indices)
}
fn representative(entries: &[ZipName], analysis: &Analysis, limit: usize) -> Vec<u32> {
    if limit == 0 || entries.is_empty() {
        return Vec::new();
    }
    let mut groups = BTreeMap::new();
    let mut eligible = Vec::new();
    let mut seen = BTreeSet::new();
    let mut repair = None;
    // Try alternate encode/decode pairs on a bounded, spread-out sample.
    // Running all codecs for every already-Unicode path dwarfs listing cost.
    let repair_stride = entries.len().div_ceil(48);
    for (i, (entry, d)) in entries.iter().zip(&analysis.decisions).enumerate() {
        let native = entry.native_name();
        if native.is_some_and(str::is_ascii) || !seen.insert((&entry.raw_name, native)) {
            continue;
        }
        if repair.is_none()
            && (eligible.len() < 4 || i % repair_stride == 0)
            && native.is_some_and(|v| !smartzip_encoding::repairs(v).is_empty())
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
