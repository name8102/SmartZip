//! Exact codec operations. A repair is a user-selected reinterpretation, not
//! replacement-character substitution; the original must be recoverable.
use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// Upper half of the DOS OEM character set often assumed for unflagged ZIPs.
const CP437: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ', 'Æ',
    'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú', 'ñ', 'Ñ',
    'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕',
    '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦',
    '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐',
    '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', '≡', '±',
    '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];
fn dos(label: &str) -> bool {
    label.eq_ignore_ascii_case("cp437") || label == "437" || label.eq_ignore_ascii_case("ibm437")
}
fn latin(label: &str) -> bool {
    ["iso-8859-1", "latin1", "latin-1"]
        .iter()
        .any(|v| label.eq_ignore_ascii_case(v))
}
fn codec(label: &str) -> Option<&'static Encoding> {
    for (alias, normalized) in [
        ("cp932", "shift_jis"),
        ("cp936", "gbk"),
        ("cp949", "euc-kr"),
        ("cp950", "big5"),
    ] {
        if label.eq_ignore_ascii_case(alias) {
            return Encoding::for_label_no_replacement(normalized.as_bytes());
        }
    }
    Encoding::for_label_no_replacement(label.as_bytes())
}
pub fn supported(label: &str) -> bool {
    dos(label) || latin(label) || codec(label).is_some()
}
pub fn decode_name(raw: &[u8], encoding: &str) -> Option<String> {
    if dos(encoding) {
        return Some(
            raw.iter()
                .map(|&b| {
                    if b < 128 {
                        char::from(b)
                    } else {
                        CP437[(b - 128) as usize]
                    }
                })
                .collect(),
        );
    }
    if latin(encoding) {
        return Some(raw.iter().copied().map(char::from).collect());
    }
    let enc = codec(encoding)?;
    enc.decode_without_bom_handling_and_without_replacement(raw)
        .map(|v| v.into_owned())
}

pub fn encode_name(text: &str, encoding: &str) -> Option<Vec<u8>> {
    if dos(encoding) {
        return text
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    Some(c as u8)
                } else {
                    CP437.iter().position(|&x| x == c).map(|n| 128 + n as u8)
                }
            })
            .collect();
    }
    if latin(encoding) {
        return text.chars().map(|c| u8::try_from(c as u32).ok()).collect();
    }
    let enc = codec(encoding)?;
    let (bytes, used, loss) = enc.encode(text);
    (!loss && enc == used).then(|| bytes.into_owned())
}

/// If UTF-8 was read as Windows-1252, use from="windows-1252", to="utf-8".
/// Reject ambiguous mappings in either direction (e.g. Shift-JIS yen aliases).
pub fn repair(text: &str, from: &str, to: &str) -> Option<String> {
    if text.contains('\u{fffd}') {
        return None;
    }
    let raw = encode_name(text, from)?;
    if decode_name(&raw, from)?.as_str() != text {
        return None;
    }
    let restored = decode_name(&raw, to)?;
    if restored.contains('\u{fffd}') || encode_name(&restored, to)? != raw {
        return None;
    }
    Some(restored)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum NameTransform {
    /// Decode the original bytes, even for an incorrectly set UTF-8 flag.
    Decode { encoding: String },
    /// Repair the text from the default interpretation.
    Repair { from: String, to: String },
}

#[derive(Default, Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NameRules {
    /// Legacy names only; trusted Unicode and ASCII names stay untouched.
    pub default: Option<String>,
    /// Keyed by original index, never display order or a possibly duplicated name.
    pub overrides: BTreeMap<u32, NameTransform>,
}

impl NameRules {
    pub fn is_auto(&self) -> bool {
        self.default.is_none() && self.overrides.is_empty()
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
        automatic: &str,
    ) -> Option<String> {
        let change = self.overrides.get(&index);
        if let Some(NameTransform::Decode { encoding }) = change {
            return decode_name(raw, encoding);
        }
        let value = match native {
            Some(name) => name.to_owned(),
            None => decode_name(raw, self.default.as_deref().unwrap_or(automatic))?,
        };
        if let Some(NameTransform::Repair { from, to }) = change {
            repair(&value, from, to)
        } else {
            Some(value)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    pub transform: NameTransform,
    pub name: String,
}

/// Candidate repairs are explicitly offered, never silently applied.
pub fn repairs(text: &str) -> Vec<Choice> {
    let mut results = Vec::new();
    if text.is_ascii() || text.contains('\u{fffd}') {
        return results;
    }
    for from in [
        "windows-1252",
        "latin1",
        "CP437",
        "GB18030",
        "Big5",
        "Shift_JIS",
        "EUC-JP",
        "EUC-KR",
        "windows-1251",
    ] {
        if let Some(restored) = repair(text, from, "UTF-8") {
            if restored != text
                && !restored.chars().any(char::is_control)
                && !results.iter().any(|c: &Choice| c.name == restored)
            {
                results.push(Choice {
                    transform: NameTransform::Repair {
                        from: from.into(),
                        to: "UTF-8".into(),
                    },
                    name: restored,
                });
            }
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn double_decoding_is_reversible() {
        for label in ["latin1", "CP437", "windows-1252"] {
            let text = "Résumé et café";
            let wrong = decode_name(text.as_bytes(), label).unwrap();
            assert_eq!(repair(&wrong, label, "UTF-8").unwrap(), text);
            assert_eq!(repair(text, "UTF-8", label).unwrap(), wrong);
            assert!(repairs(&wrong).iter().any(|v| v.name == text));
        }
        let chinese = "照片/春天.jpg";
        let wrong = decode_name(chinese.as_bytes(), "latin1").unwrap();
        assert_eq!(repair(&wrong, "latin1", "UTF-8").unwrap(), chinese);
        assert!(repair("失�", "UTF-8", "GBK").is_none());
        assert!(repair("¥", "Shift_JIS", "UTF-8").is_none());
        assert!(repair("中文", "latin1", "UTF-8").is_none());
        assert!(repair("ok", "nonsense", "UTF-8").is_none());
    }
    #[test]
    fn cp437_is_a_bijection() {
        let raw: Vec<u8> = (0..=255).collect();
        assert_eq!(
            encode_name(&decode_name(&raw, "cp437").unwrap(), "CP437").unwrap(),
            raw
        );
    }
}
