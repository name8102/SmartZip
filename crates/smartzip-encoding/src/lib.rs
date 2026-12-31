//! Lossless name decoding, mixed-source analysis and explicit repairs. The
//! detector can operate on ordinary byte strings; no ZIP or filesystem types.
mod repair;
pub use repair::{decode_name, encode_name, repair, supported, Choice, NameTransform};
mod profile;
pub use profile::{Profile, SCORER_VERSION};
mod analysis;
pub use analysis::{Analysis, Decision, Evidence, NameInput};
use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
mod text;
pub use analysis::{decode_candidates, detect, detect_with_profile};
pub use repair::{diagnose, repair_candidates, Damage, Search};
pub use text::{
    decode_as, decode_document, document_bom, probe_document, Document, DocumentProbe, Extent,
};

pub const CANDIDATES: &[&str] = &[
    "UTF-8",
    "GB18030",
    "GBK",
    "Big5",
    "Shift_JIS",
    "EUC-JP",
    "EUC-KR",
    "windows-1252",
    "CP437",
    "windows-1251",
    "latin1",
];

fn guess(bytes: &[u8], complete: bool) -> &'static str {
    guess_with(bytes, complete, Iso2022JpDetection::Deny)
}

fn guess_with(bytes: &[u8], complete: bool, escapes: Iso2022JpDetection) -> &'static str {
    let mut detector = EncodingDetector::new(escapes);
    detector.feed(bytes, complete);
    match detector.guess(None, Utf8Detection::Allow).name() {
        "GBK" => "GB18030",
        name => name,
    }
}

#[cfg(test)]
mod tests;
