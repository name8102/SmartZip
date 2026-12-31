//! Exact codec operations. A repair is a user-selected reinterpretation, not
//! replacement-character substitution; the original must be recoverable.
use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};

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
pub(super) fn single_byte(label: &str) -> bool {
    dos(label) || latin(label)
}
pub(super) fn codec(label: &str) -> Option<&'static Encoding> {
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
    restore(&reverse(text, from)?, to)
}
fn reverse(text: &str, from: &str) -> Option<Vec<u8>> {
    let raw = encode_name(text, from)?;
    (decode_name(&raw, from)? == text).then_some(raw)
}
fn restore(raw: &[u8], to: &str) -> Option<String> {
    let restored = decode_name(raw, to)?;
    if restored.contains(char::REPLACEMENT_CHARACTER) || encode_name(&restored, to)? != raw {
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

#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    pub name: String,
    pub transform: NameTransform,
    /// Other reversible explanations yielding exactly the same text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<NameTransform>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Damage {
    /// No positive evidence of damage. Not proof of the original encoding.
    None,
    Suspected,
    /// Return to the original bytes; replacement characters are not invertible.
    Lossy,
}

#[derive(Clone, Copy, Debug)]
pub enum Search<'a> {
    /// Only plausible corrections for text with damage evidence.
    Suggested,
    /// Explicit comparison, even if the original looks normal.
    Explore,
    /// The application knows which reader produced this value.
    ReadAs(&'a str),
}

// A real Japanese field can be entirely half-width. Long vowels, voicing
// marks and full-width kana provide counterevidence to a GBK reinterpretation.
pub(super) fn halfwidth_misread(japanese: &str, chinese: &str) -> bool {
    let mut half = 0;
    let mut marks = 0;
    for c in japanese.chars() {
        match c {
            'ぁ'..='ヿ' => return false,
            'ｰ' | 'ﾞ' | 'ﾟ' => marks += 1,
            '｡'..='ﾟ' => half += 1,
            _ => {}
        }
    }
    if half < 2 || marks >= 2 {
        return false;
    }
    let mut han = 0;
    let mut familiar = 0;
    for c in chinese.chars().filter(|c| ('一'..='鿿').contains(c)) {
        han += 1;
        if "的一是了我不在人有他这为之来个你上大到们说时要就出会可也对生能而子那得于着下自中去过发后作里用道行所然家种事成方多经么法如进学都同现当没动起看定天分还开好小部其些主样理心她本前只从想实日军者意无力与长把机十民第公此已工使情明性知全三又关点正业外将两高间由问很最重并物手应战向头文体美相见被利什二等产或新己制身果加西话合回特代内信表化老给世位次度门任常先海通教儿原东声提立及比女名地国游戏梦爱传龙汉".contains(c) {
            familiar += 1;
        }
    }
    familiar >= 2 || (han >= 4 && half >= 5 && familiar > 0)
}

/// Diagnose the original, not the size of its set of alternate decodings.
pub fn diagnose(text: &str) -> Damage {
    if text.contains(char::REPLACEMENT_CHARACTER) {
        return Damage::Lossy;
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return Damage::Suspected;
    }
    if text.is_ascii() {
        return Damage::None;
    }
    let mut previous = None;
    let mut half = 0;
    let mut markers = 0;
    for ch in text.chars() {
        if matches!(ch, '｡'..='ﾟ') {
            half += 1;
        }
        if matches!(ch, '繧' | '縺' | '譁' | '銆' | '锟' | '烫' | '屯') {
            markers += 1;
        }
        if let Some(prev) = previous {
            if (matches!(
                prev,
                'Ã' | 'Â' | 'â' | 'ä' | 'å' | 'æ' | 'ç' | 'è' | 'é' | 'ð' | 'ï' | 'ã'
            ) && matches!(
                ch,
                '\u{80}'
                    ..='\u{bf}'
                        | '€'
                        | '™'
                        | 'œ'
                        | 'Œ'
                        | 'Ÿ'
                        | 'Š'
                        | 'š'
                        | 'ž'
                        | '‘'
                        | '’'
                        | '“'
                        | '”'
                        | '‹'
                        | '›'
                        | '…'
                        | '‡'
                        | '†'
                        | '•'
                        | 'ƒ'
                        | '–'
                        | '—'
                        | '‰'
            )) || matches!(
                prev,
                '├' | '┬' | 'Γ' | 'Σ' | 'σ' | 'µ' | 'τ' | 'Φ' | 'Θ' | '≡'
            ) && matches!(ch, 'Ç'..='ÿ' | '─'..='╿' | '░'..='▓' | '⌐' | '√')
            {
                return Damage::Suspected;
            }
        }
        previous = Some(ch);
    }
    if markers >= 2
        || (half >= 2
            && repair(text, "Shift_JIS", "GB18030")
                .is_some_and(|other| halfwidth_misread(text, &other)))
    {
        return Damage::Suspected;
    }
    Damage::None
}

const FROM: &[&str] = &[
    "windows-1252",
    "latin1",
    "CP437",
    "GB18030",
    "Big5",
    "Shift_JIS",
    "EUC-JP",
    "EUC-KR",
    "windows-1251",
    "UTF-8",
];
const TO: &[&str] = &[
    "UTF-8",
    "GB18030",
    "Big5",
    "Shift_JIS",
    "EUC-JP",
    "EUC-KR",
    "windows-1251",
    "windows-1252",
];

/// One step only. This is a short-field search, not an unbounded transcoder.
/// An unsupported or irreversible read has no inverse; never invent bytes.
pub fn repair_candidates(text: &str, search: Search<'_>) -> Vec<Choice> {
    if text.len() > 64 * 1024
        || text.contains(char::REPLACEMENT_CHARACTER)
        || (text.is_ascii() && !matches!(search, Search::ReadAs(_)))
        || (matches!(search, Search::Suggested) && diagnose(text) != Damage::Suspected)
    {
        return Vec::new();
    }
    let from = match &search {
        Search::ReadAs(label) => std::slice::from_ref(label),
        _ => FROM,
    };
    let mut unique: Vec<(Vec<u8>, Vec<&str>)> = Vec::new();
    for &label in from {
        let Some(raw) = reverse(text, label) else {
            continue;
        };
        if let Some((_, sources)) = unique.iter_mut().find(|(bytes, _)| bytes == &raw) {
            sources.push(label);
        } else {
            unique.push((raw, vec![label]));
        }
    }
    let mut results: Vec<Choice> = Vec::new();
    for (raw, sources) in unique {
        for &to in TO {
            let suggested = matches!(search, Search::Suggested);
            if suggested && to != "UTF-8" && !(to == "GB18030" && sources.contains(&"Shift_JIS")) {
                continue;
            }
            let Some(name) = restore(&raw, to) else {
                continue;
            };
            if name == text
                || name.chars().any(char::is_control)
                || (suggested
                    && (diagnose(&name) != Damage::None
                        || to == "GB18030" && !halfwidth_misread(text, &name)))
            {
                continue;
            }
            let mut paths = sources.iter().map(|from| NameTransform::Repair {
                from: (*from).into(),
                to: to.into(),
            });
            if let Some(choice) = results.iter_mut().find(|choice| choice.name == name) {
                choice.aliases.extend(paths);
            } else {
                results.push(Choice {
                    name,
                    transform: paths.next().unwrap(),
                    aliases: paths.collect(),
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
            assert!(repair_candidates(&wrong, Search::Explore)
                .iter()
                .any(|v| v.name == text));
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
