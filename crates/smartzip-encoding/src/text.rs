//! Strict document decoding. A caller reading a prefix may omit only an
//! incomplete final sequence; malformed interior bytes are never discarded.
use super::{decode_name, guess, repair::codec};
use encoding_rs::{DecoderResult, Encoding};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extent {
    Complete,
    Prefix,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub text: String,
    pub encoding: &'static str,
    pub bom: bool,
}

/// Decode a caller-selected codec. The caller decides whether a BOM is data.
pub fn decode_as(raw: &[u8], label: &str, extent: Extent) -> Option<String> {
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
    if let Some((enc, skip)) = Encoding::for_bom(raw) {
        return Some(Document {
            text: decode_as(&raw[skip..], enc.name(), extent)?,
            encoding: enc.name(),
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
    if let Some(text) = read("UTF-8") {
        return Some(text);
    }
    if legacy.len() < 2 {
        return read(*legacy.first()?);
    }
    let sample = &raw[..raw.len().min(32 * 1024)];
    let best = guess(
        sample,
        extent == Extent::Complete && sample.len() == raw.len(),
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
