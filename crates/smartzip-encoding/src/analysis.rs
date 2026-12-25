use super::*;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub struct NameInput<'a> {
    pub raw: &'a [u8],
    /// An authoritative value, such as a validated Unicode path extension.
    pub native: Option<&'a str>,
}
#[derive(Clone, Copy, Debug)]
pub struct Decision {
    pub encoding: &'static str,
    pub confidence: f32,
    pub native: bool,
}
pub struct Analysis {
    pub decisions: Vec<Decision>,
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

pub(super) fn decide(detector: &mut ArchiveEncodingDetector, raw: &[u8]) -> Decision {
    if std::str::from_utf8(raw).is_ok() {
        return Decision {
            encoding: "UTF-8",
            confidence: if raw.is_ascii() { 1.0 } else { 0.98 },
            native: false,
        };
    }
    let guess = detector.guess(raw);
    let original = decode_name(raw, guess);
    let initial = original
        .as_ref()
        .map(|s| quality(raw, s, guess))
        .unwrap_or(-3.0);
    let evidence = raw.iter().filter(|b| !b.is_ascii()).count();
    let mut label = guess;
    let mut best = initial + if cjk(guess) { 0.55 } else { 0.26 };
    // A short run of high bytes gives the statistical detector very little
    // context. Prefer a consistent script to controls or isolated punctuation.
    if initial < 0.65 || (evidence <= 6 && !cjk(guess)) {
        for &candidate in [
            "GB18030",
            "Big5",
            "Shift_JIS",
            "EUC-JP",
            "EUC-KR",
            "windows-1252",
            "CP437",
        ]
        .iter()
        {
            let Some(text) = decode_name(raw, candidate) else {
                continue;
            };
            let mut score = quality(raw, &text, candidate);
            if candidate == "CP437" {
                score -= 0.25
            }
            if score > best {
                best = score;
                label = candidate
            }
        }
    }
    if decode_name(raw, label).is_none() {
        label = "CP437"
    }
    // Han-only byte pairs are often simultaneously valid Chinese and
    // Japanese with no script-specific cues. Keep a low confidence even
    // when a statistical label was selected rather than a fallback.
    let ambiguous = cjk(label)
        && evidence <= 16
        && decode_name(raw, label).is_some_and(|s| s.chars().filter(|c| !c.is_ascii()).all(han))
        && ["GB18030", "Big5", "Shift_JIS", "EUC-JP"]
            .iter()
            .any(|&other| {
                other != label
                    && decode_name(raw, other)
                        .is_some_and(|s| s.chars().filter(|c| !c.is_ascii()).all(han))
            });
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
    }
}

pub(super) fn alternatives(raw: &[u8], choice: Decision) -> Vec<EncodingCandidate> {
    let mut candidates = vec![EncodingCandidate {
        name: choice.encoding.into(),
        confidence: choice.confidence,
    }];
    if raw.is_ascii() {
        return candidates;
    }
    for &label in CANDIDATES {
        if label == choice.encoding || label == "GBK" && choice.encoding == "GB18030" {
            continue;
        }
        if let Some(decoded) = decode_name(raw, label) {
            let confidence = (choice.confidence - 0.08)
                .min((quality(raw, &decoded, label) * 0.5).clamp(0.05, 0.55));
            candidates.push(EncodingCandidate {
                name: label.into(),
                confidence,
            });
        }
    }
    candidates[1..].sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    candidates
}

impl Analysis {
    pub fn new<'a>(names: impl IntoIterator<Item = NameInput<'a>>) -> Self {
        let names: Vec<_> = names.into_iter().collect();
        let mut detector = ArchiveEncodingDetector::new();
        let mut decisions = Vec::with_capacity(names.len());
        let mut legacy = Vec::new();
        let mut votes = BTreeMap::new();
        for (i, name) in names.iter().enumerate() {
            let d = if name.native.is_some() || name.raw.is_ascii() {
                Decision {
                    encoding: "UTF-8",
                    confidence: 1.0,
                    native: true,
                }
            } else {
                decide(&mut detector, name.raw)
            };
            if !d.native && d.encoding != "UTF-8" {
                legacy.push(i);
                *votes.entry(d.encoding).or_insert(0usize) += 1;
            }
            decisions.push(d);
        }
        // A coherent batch can disambiguate short or repeated names. Neither
        // authoritative names nor valid unflagged UTF-8 get outvoted. Keep
        // dissenting evidence in a mixed batch rather than forcing one codec.
        if legacy.len() > 1 {
            let mut sample = Vec::new();
            for &i in legacy.iter().step_by(legacy.len().div_ceil(1024)) {
                let raw = names[i].raw;
                if sample.len() + raw.len() > 128 * 1024 {
                    break;
                }
                sample.extend_from_slice(raw);
                sample.push(b'/');
            }
            let aggregate = detector.guess(&sample);
            let (winner, count) = votes.into_iter().max_by_key(|(_, n)| *n).unwrap();
            if count * 5 >= legacy.len() * 3 || legacy.len() <= 3 && aggregate == winner {
                let strong = count * 5 >= legacy.len() * 4
                    || aggregate == winner && count * 3 >= legacy.len() * 2;
                for i in legacy.iter().copied() {
                    let d = &mut decisions[i];
                    if d.encoding == winner {
                        if aggregate == winner
                            && strong
                            && legacy.len() >= 3
                            && d.confidence >= 0.56
                        {
                            d.confidence = 0.93
                        }
                        continue;
                    }
                    let raw = names[i].raw;
                    if d.confidence >= 0.8 || (!strong && d.confidence > 0.56) {
                        continue;
                    }
                    let Some(alternative) = decode_name(raw, winner) else {
                        continue;
                    };
                    let current = decode_name(raw, d.encoding).unwrap_or_default();
                    let delta =
                        quality(raw, &alternative, winner) - quality(raw, &current, d.encoding);
                    if delta >= -0.21 && (aggregate == winner || strong && delta > 0.0) {
                        d.encoding = winner;
                        d.confidence = 0.64;
                    }
                }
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
        }
    }
}
