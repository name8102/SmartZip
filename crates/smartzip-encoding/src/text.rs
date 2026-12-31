//! Strict document decoding. A caller reading a prefix may omit only an
//! incomplete final sequence; malformed interior bytes are never discarded.
use super::{decode_name, repair::codec};
use chardetng::Iso2022JpDetection;
use encoding_rs::{DecoderResult, Encoding};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extent {
    Complete,
    Prefix,
}

/// A byte-level observation, not authorization to rewrite text. The caller
/// controls the sample size and can reject the guessed label before decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentProbe {
    pub encoding: &'static str,
    pub bom_bytes: usize,
}

/// Only inspect the mark. Explicit encodings and priority lists need no
/// statistical pass. Test UTF-32LE before its shared UTF-16LE prefix.
pub fn document_bom(raw: &[u8]) -> Option<DocumentProbe> {
    let (encoding, bom_bytes) = if raw.starts_with(&[0xff, 0xfe, 0, 0]) {
        ("UTF-32LE", 4)
    } else if raw.starts_with(&[0, 0, 0xfe, 0xff]) {
        ("UTF-32BE", 4)
    } else {
        let (label, skip) = Encoding::for_bom(raw)?;
        (label.name(), skip)
    };
    Some(DocumentProbe {
        encoding,
        bom_bytes,
    })
}

/// Probe one document sample. Stateful escape sequences are meaningful in
/// documents, unlike unmarked individual path components. Feed EOF only for
/// complete inputs so a split final sequence isn't treated as corruption.
pub fn probe_document(raw: &[u8], extent: Extent) -> DocumentProbe {
    document_bom(raw).unwrap_or_else(|| DocumentProbe {
        encoding: unmarked(raw, extent),
        bom_bytes: 0,
    })
}

fn unmarked(raw: &[u8], extent: Extent) -> &'static str {
    super::guess_with(raw, extent == Extent::Complete, Iso2022JpDetection::Allow)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub text: String,
    pub encoding: &'static str,
    pub bom: bool,
}

/// Decode a caller-selected codec. The caller decides whether a BOM is data.
pub fn decode_as(raw: &[u8], label: &str, extent: Extent) -> Option<String> {
    let little = label.eq_ignore_ascii_case("UTF-32LE");
    if little || label.eq_ignore_ascii_case("UTF-32BE") {
        let units = raw.chunks_exact(4);
        if extent == Extent::Complete && !units.remainder().is_empty() {
            return None;
        }
        return units
            .map(|bytes| {
                let word = bytes.try_into().ok()?;
                char::from_u32(if little {
                    u32::from_le_bytes(word)
                } else {
                    u32::from_be_bytes(word)
                })
            })
            .collect();
    }
    if extent == Extent::Complete || super::repair::single_byte(label) {
        return decode_name(raw, label);
    }
    let mut decoder = codec(label)?.new_decoder_without_bom_handling();
    let mut text =
        String::with_capacity(decoder.max_utf8_buffer_length_without_replacement(raw.len())?);
    let (status, read) = decoder.decode_to_string_without_replacement(raw, &mut text, false);
    (status == DecoderResult::InputEmpty && read == raw.len()).then_some(text)
}

/// A BOM is authoritative for documents, not for filenames. Without one,
/// prefer UTF-8 then restrict statistical guesses and fallback to the supplied
/// list. An empty fallback list means UTF only. No replacement decoding.
pub fn decode_document(raw: &[u8], extent: Extent, legacy: &[&'static str]) -> Option<Document> {
    if let Some(DocumentProbe {
        encoding,
        bom_bytes,
    }) = document_bom(raw)
    {
        return Some(Document {
            text: decode_as(&raw[bom_bytes..], encoding, extent)?,
            encoding,
            bom: true,
        });
    }
    let read = |label| {
        decode_as(raw, label, extent).map(|text| Document {
            text,
            encoding: label,
            bom: false,
        })
    };
    // A legal ISO-2022-JP stream is also ASCII. Do not accept arbitrary ESC
    // bytes as evidence, or silently enable a codec the caller excluded.
    if raw.contains(&0x1b)
        && legacy.iter().any(|s| s.eq_ignore_ascii_case("ISO-2022-JP"))
        && unmarked(raw, extent) == "ISO-2022-JP"
    {
        return read("ISO-2022-JP");
    }
    if let Some(text) = read("UTF-8") {
        return Some(text);
    }
    if legacy.len() < 2 {
        return read(*legacy.first()?);
    }
    let sample = &raw[..raw.len().min(32 * 1024)];
    let best = unmarked(
        sample,
        if sample.len() == raw.len() {
            extent
        } else {
            Extent::Prefix
        },
    );
    let preferred = legacy
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(best));
    if let Some(selected) = preferred.and_then(read) {
        if selected.encoding.eq_ignore_ascii_case("GB18030")
            && sample.len() == raw.len()
            && raw
                .iter()
                .filter(|&&b| !b.is_ascii())
                .all(|b| (0xa1..=0xdf).contains(b))
            && raw.iter().filter(|&&b| !b.is_ascii()).nth(5).is_some()
        {
            if let Some(kana) = legacy
                .iter()
                .copied()
                .find(|s| s.eq_ignore_ascii_case("Shift_JIS"))
                .and_then(read)
            {
                if !super::repair::halfwidth_misread(&kana.text, &selected.text) {
                    return Some(kana);
                }
            }
        }
        return Some(selected);
    }
    legacy
        .iter()
        .copied()
        .filter(|&label| Some(label) != preferred)
        .find_map(read)
}
