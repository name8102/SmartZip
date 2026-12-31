use super::*;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    Authoritative,
    Ascii,
    Utf8,
    Statistical,
    Group,
    Directory,
    MixedPath,
}

#[derive(Clone, Copy)]
pub struct NameInput<'a> {
    pub raw: &'a [u8],
    /// An authoritative value, such as a validated Unicode path extension.
    pub native: Option<&'a str>,
}
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Decision {
    pub encoding: &'static str,
    pub confidence: f32,
    pub native: bool,
    pub evidence: Evidence,
}
pub struct Analysis {
    pub decisions: Vec<Decision>,
    mixed_paths: HashMap<usize, String>,
    /// Counts of non-ASCII, non-authoritative names by codec.
    pub counts: BTreeMap<&'static str, usize>,
    pub confidence: f32,
}

fn han(c: char) -> bool {
    matches!(c,'\u{3400}'..='\u{9fff}'|'\u{f900}'..='\u{faff}'|'\u{20000}'..='\u{323af}')
}
fn kana(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}')
}
fn hangul(c: char) -> bool {
    matches!(c,'\u{ac00}'..='\u{d7af}'|'\u{1100}'..='\u{11ff}')
}
fn suspicious(c: char) -> bool {
    c.is_control()
        || matches!(c,'\u{fffd}'|'\u{e000}'..='\u{f8ff}'|'\u{00ad}'|'\u{ff61}'..='\u{ff65}')
}
fn cjk(label: &str) -> bool {
    matches!(
        label,
        "GB18030" | "GBK" | "Big5" | "Shift_JIS" | "EUC-JP" | "EUC-KR"
    )
}

// Quality is not a probability. Use it only to break ties among *strictly*
// decodable labels. Short Han-only names have little discriminating evidence.
fn quality(raw: &[u8], value: &str, label: &str) -> f32 {
    let mut score = 0.0;
    let mut n = 0;
    for c in value.chars().filter(|c| !c.is_ascii() || c.is_control()) {
        n += 1;
        score += if suspicious(c) {
            -2.5
        } else if kana(c) && matches!(label, "Shift_JIS" | "EUC-JP") {
            1.3
        } else if hangul(c) && label == "EUC-KR" {
            1.1
        } else if han(c) && cjk(label) {
            if label == "EUC-KR" {
                0.25
            } else {
                0.9
            }
        } else if matches!(c, '\u{ff66}'..='\u{ff9f}') {
            0.15
        } else if c.is_alphabetic() {
            if cjk(label) {
                -0.4
            } else {
                0.75
            }
        } else {
            0.0
        };
    }
    // CP949 and GB18030 accept many Shift-JIS pairs as rare extension
    // characters. A run of extension-only output isn't positive evidence for
    // common Korean or Chinese text merely because it has the right script.
    let extended = raw.iter().filter(|&&b| (0x81..0xa1).contains(&b)).count();
    let penalty = if matches!(label, "EUC-KR" | "GB18030" | "GBK") {
        0.8 * (extended as f32 / n.max(1) as f32).min(1.0)
    } else {
        0.0
    };
    score / (n.max(1) as f32) - penalty
}

/// One complete unmarked field. A codec guess is evidence, not permission to
/// replace undecodable bytes. No mutable detector state crosses field boundaries.
pub fn detect(raw: &[u8]) -> Decision {
    if let Ok(text) = std::str::from_utf8(raw) {
        let ascii = text.is_ascii();
        return Decision {
            encoding: "UTF-8",
            confidence: if ascii {
                1.0
            } else if implausible_utf8(text) {
                0.56
            } else {
                0.98
            },
            native: ascii,
            evidence: if ascii {
                Evidence::Ascii
            } else {
                Evidence::Utf8
            },
        };
    }
    let guess = guess(raw, true);
    let original = decode_name(raw, guess);
    let initial = original
        .as_ref()
        .map(|s| quality(raw, s, guess))
        .unwrap_or(f32::NEG_INFINITY);
    let evidence = raw.iter().filter(|b| !b.is_ascii()).count();
    let mut label = guess;
    let mut best = initial + if cjk(guess) { 0.55 } else { 0.26 };
    // Most names have a single plausible codec. Cache features, not every
    // rendered name, for the ambiguous tail of the distribution.
    let mut only_han = original.as_deref().is_some_and(han_only);
    let mut other_han = false;
    let compare = initial < 0.65 || (evidence <= 6 && !cjk(guess));
    for candidate in [
        "GB18030",
        "Big5",
        "Shift_JIS",
        "EUC-JP",
        "EUC-KR",
        "windows-1252",
        "CP437",
    ] {
        if candidate == guess
            || (!compare && !(only_han && evidence <= 16 && cjk(label) && !other_han))
        {
            continue;
        }
        let Some(text) = decode_name(raw, candidate) else {
            continue;
        };
        let all_han =
            han_only(&text) && matches!(candidate, "GB18030" | "Big5" | "Shift_JIS" | "EUC-JP");
        if compare {
            let score =
                quality(raw, &text, candidate) - if candidate == "CP437" { 0.25 } else { 0.0 };
            if score > best {
                other_han |= only_han && cjk(label);
                only_han = all_han;
                best = score;
                label = candidate;
                continue;
            }
        }
        other_han |= all_han;
    }
    let ambiguous = cjk(label) && evidence <= 16 && only_han && other_han;
    let confidence = if label != guess || initial < 0.55 {
        0.45
    } else if evidence <= 4 {
        0.56
    } else if evidence <= 8 || ambiguous {
        0.68
    } else {
        0.84
    };
    Decision {
        encoding: label,
        confidence,
        native: false,
        evidence: Evidence::Statistical,
    }
}

fn han_only(text: &str) -> bool {
    text.chars().filter(|c| !c.is_ascii()).all(han)
}

// Short accidental UTF-8 runs often alternate unrelated scripts or
// modifier characters. Lower the score, but do not override without local
// byte evidence. ASCII suffixes and numeric sequence numbers add no evidence.
fn implausible_utf8(text: &str) -> bool {
    let mut latin = false;
    let mut other = false;
    for c in text.chars().filter(|c| !c.is_ascii()) {
        match c {
            '\u{00bc}'..='\u{00be}' | '\u{02b0}'..='\u{02ff}' => return true,
            '\u{00c0}'..='\u{024f}' => latin = true,
            '\u{0370}'..='\u{052f}' => other = true,
            _ if suspicious(c) => return true,
            _ => {}
        }
    }
    latin && other
}

/// A slash is never a trail byte in the accepted stateless legacy codecs.
/// Backslashes are: a Shift_JIS 表 ends in 0x5c. Only accept a separator
/// after a complete sequence, and never rescan an already consumed segment.
fn parent_end(raw: &[u8], codec: &str) -> usize {
    let mut start = 0;
    let mut parent = 0;
    for (pos, b) in raw.iter().enumerate() {
        if !matches!(b, b'/' | b'\\') {
            continue;
        }
        if *b == b'/'
            || pos == start
            || raw[pos - 1].is_ascii()
            || decode_name(&raw[start..pos], codec).is_some()
        {
            parent = pos + 1;
        }
        start = pos + 1;
    }
    parent
}

fn group(
    names: &[NameInput<'_>],
    indices: &[usize],
    decisions: &mut [Decision],
    local: bool,
    mixed_paths: &mut HashMap<usize, String>,
) {
    let mut votes = BTreeMap::new();
    let mut legacy = Vec::new();
    for &i in indices {
        let d = decisions[i];
        if d.encoding != "UTF-8" {
            legacy.push(i);
            *votes.entry(d.encoding).or_insert(0usize) += 1;
        }
    }
    if legacy.len() < 2 {
        return;
    }
    let (winner, count) = votes.into_iter().max_by_key(|(_, n)| *n).unwrap();
    let mut sample = Vec::new();
    for &i in legacy.iter().step_by(legacy.len().div_ceil(1024)) {
        let raw = names[i].raw;
        if sample.len() + raw.len() > 128 * 1024 {
            break;
        }
        sample.extend_from_slice(raw);
        sample.push(b'/');
    }
    let aggregate = guess(&sample, true);
    if count * 5 < legacy.len() * 3 && !(legacy.len() <= 3 && aggregate == winner) {
        return;
    }
    let strong =
        count * 5 >= legacy.len() * 4 || aggregate == winner && count * 3 >= legacy.len() * 2;
    let evidence = if local {
        Evidence::Directory
    } else {
        Evidence::Group
    };
    for &i in indices {
        let d = &mut decisions[i];
        if !local && matches!(d.evidence, Evidence::Directory | Evidence::MixedPath) {
            continue;
        }
        if d.encoding == winner {
            if aggregate == winner && strong && legacy.len() >= 3 && d.confidence >= 0.56 {
                d.confidence = 0.93;
            }
            d.evidence = evidence;
            continue;
        }
        let raw = names[i].raw;
        if local && strong && count >= 2 {
            let end = parent_end(raw, d.encoding);
            let (parent, leaf) = raw.split_at(end);
            if !parent.is_ascii() && parent_end(parent, winner) == end {
                if let (Some(prefix), Some(current)) =
                    (decode_name(parent, winner), decode_name(parent, d.encoding))
                {
                    // Unmarked, natural UTF-8 must not turn into unrelated
                    // text just because a legacy subtree shares its bytes.
                    if current != prefix && (d.encoding != "UTF-8" || implausible_utf8(&current)) {
                        let preserve_leaf = d.encoding == "UTF-8"
                            && std::str::from_utf8(leaf)
                                .is_ok_and(|v| !v.is_ascii() && !implausible_utf8(v));
                        if !preserve_leaf
                            && decode_name(leaf, winner).is_some()
                            && (d.confidence < 0.8 || d.encoding == "UTF-8")
                        {
                            d.encoding = winner;
                            d.evidence = Evidence::Directory;
                        } else if let Some(leaf) = decode_name(leaf, d.encoding) {
                            mixed_paths.insert(i, prefix + &leaf);
                            d.evidence = Evidence::MixedPath;
                        }
                        d.confidence = 0.64;
                        continue;
                    }
                }
            }
        }
        if d.encoding == "UTF-8" || d.confidence >= 0.8 || (!strong && d.confidence > 0.56) {
            continue;
        }
        let Some(alternative) = decode_name(raw, winner) else {
            continue;
        };
        let current = decode_name(raw, d.encoding).unwrap_or_default();
        let delta = quality(raw, &alternative, winner) - quality(raw, &current, d.encoding);
        if delta >= -0.21 && (aggregate == winner || strong && delta > 0.0) {
            d.encoding = winner;
            d.confidence = 0.64;
            d.evidence = evidence;
        }
    }
}

impl Analysis {
    /// Group related metadata fields without interpreting separators.
    pub fn fields<'a>(names: impl IntoIterator<Item = NameInput<'a>>) -> Self {
        Self::analyze(names.into_iter().collect(), false)
    }
    /// Group complete paths by their byte-identical, character-aligned parent.
    pub fn paths<'a>(names: impl IntoIterator<Item = NameInput<'a>>) -> Self {
        Self::analyze(names.into_iter().collect(), true)
    }
    fn analyze(names: Vec<NameInput<'_>>, paths: bool) -> Self {
        let mut decisions = Vec::with_capacity(names.len());
        let mut unique = HashMap::<&[u8], usize>::new();
        let mut duplicates = Vec::new();
        let mut indices = Vec::new();
        let mut parents = HashMap::<&[u8], Vec<usize>>::new();
        for (i, name) in names.iter().enumerate() {
            if name.native.is_some() || name.raw.is_ascii() {
                decisions.push(Decision {
                    encoding: "UTF-8",
                    confidence: 1.0,
                    native: true,
                    evidence: if name.native.is_some() {
                        Evidence::Authoritative
                    } else {
                        Evidence::Ascii
                    },
                });
                continue;
            }
            if let Some(&first) = unique.get(name.raw) {
                decisions.push(decisions[first]);
                duplicates.push((i, first));
                continue;
            }
            unique.insert(name.raw, i);
            let d = detect(name.raw);
            if paths {
                let end = parent_end(name.raw, d.encoding);
                if end > 0 {
                    parents.entry(&name.raw[..end]).or_default().push(i);
                }
            }
            indices.push(i);
            decisions.push(d);
        }
        let mut mixed_paths = HashMap::new();
        for rows in parents.values().filter(|rows| rows.len() > 1) {
            group(&names, rows, &mut decisions, true, &mut mixed_paths);
        }
        group(&names, &indices, &mut decisions, false, &mut mixed_paths);
        for (i, first) in duplicates {
            decisions[i] = decisions[first];
            if let Some(value) = mixed_paths.get(&first).cloned() {
                mixed_paths.insert(i, value);
            }
        }
        let mut counts = BTreeMap::new();
        let mut confidence = 1.0f32;
        for d in decisions.iter().filter(|d| !d.native) {
            *counts.entry(d.encoding).or_default() += 1;
            confidence = confidence.min(d.confidence);
        }
        Self {
            decisions,
            counts,
            confidence,
            mixed_paths,
        }
    }
    pub fn has_mixed_paths(&self) -> bool {
        !self.mixed_paths.is_empty()
    }
    pub fn decode(&self, index: usize, input: NameInput<'_>) -> Option<String> {
        let d = self.decisions.get(index)?;
        if let Some(text) = input.native {
            return Some(text.to_owned());
        }
        if let Some(text) = self.mixed_paths.get(&index) {
            return Some(text.clone());
        }
        decode_name(input.raw, d.encoding)
    }
}
