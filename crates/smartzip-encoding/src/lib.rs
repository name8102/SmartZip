//! Lossless name decoding, mixed-source analysis and explicit repairs. The
//! detector can operate on ordinary byte strings; no ZIP or filesystem types.
mod repair;
pub use repair::{
    decode_name, encode_name, repair, repairs, supported, Choice, NameRules, NameTransform,
};
mod analysis;
pub use analysis::{Analysis, Decision, NameInput};
use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use serde::{Deserialize, Serialize};

pub const CJK_CANDIDATES: &[&str] = &[
    "UTF-8",
    "GB18030",
    "GBK",
    "Big5",
    "Shift_JIS",
    "EUC-JP",
    "EUC-KR",
];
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncodingDetectionResult {
    pub selected: String,
    pub confidence: f32,
    pub candidates: Vec<EncodingCandidate>,
    pub decoded_sample: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EncodingCandidate {
    pub name: String,
    pub confidence: f32,
}

pub struct ArchiveEncodingDetector {
    detector: EncodingDetector,
}

impl Default for ArchiveEncodingDetector {
    fn default() -> Self {
        Self {
            detector: EncodingDetector::new(Iso2022JpDetection::Allow),
        }
    }
}

impl ArchiveEncodingDetector {
    pub fn new() -> Self {
        Self::default()
    }
    fn guess(&mut self, bytes: &[u8]) -> &'static str {
        self.detector.feed(bytes, true);
        let encoding = self.detector.guess(None, Utf8Detection::Allow);
        self.detector = EncodingDetector::new(Iso2022JpDetection::Allow);
        match encoding.name() {
            "GBK" => "GB18030",
            name => name,
        }
    }
    pub fn detect(&mut self, bytes: &[u8]) -> EncodingDetectionResult {
        let decision = analysis::decide(self, bytes);
        let decoded = decode_name(bytes, decision.encoding).unwrap_or_default();
        let alternatives = analysis::alternatives(bytes, decision);
        EncodingDetectionResult {
            selected: decision.encoding.into(),
            confidence: decision.confidence,
            candidates: alternatives,
            decoded_sample: sample(&decoded),
        }
    }
}

fn sample(text: &str) -> String {
    text.chars()
        .take(80)
        .map(|ch| {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                '\u{FFFD}'
            } else {
                ch
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::*;

    #[test]
    fn detects_utf8_quickly() {
        let mut detector = ArchiveEncodingDetector::new();
        let result = detector.detect("你好世界hello.zip".as_bytes());
        assert_eq!(result.selected, "UTF-8");
        assert!(result.confidence > 0.8);
    }

    #[test]
    fn detects_shift_jis() {
        // 日本語のテストファイル in Shift_JIS (enough data for chardetng)
        let shift_jis = b"\x93\xFA\x96{\x8C\xEA\x82\xCC\x83e\x83X\x83g\x83t\x83@\x83C\x83\x8B";
        let mut detector = ArchiveEncodingDetector::new();
        let result = detector.detect(shift_jis);
        assert!(
            result.candidates.iter().any(|c| c.name == "Shift_JIS"),
            "Shift_JIS should appear in candidates: {:?}",
            result.candidates
        );
    }

    #[test]
    fn detects_gbk() {
        // 你好世界欢迎使用解压缩工具 in GBK
        let gbk = b"\xC4\xE3\xBA\xC3\xCA\xC0\xBD\xE7\xBB\xB6\xD3\xAD\xCA\xB9\xD3\xC3\xBD\xE2\xD1\xB9\xCB\xF5\xB9\xA4\xBE\xDF";
        let mut detector = ArchiveEncodingDetector::new();
        let result = detector.detect(gbk);
        assert!(
            result
                .candidates
                .iter()
                .any(|c| c.name == "GBK" || c.name == "GB18030"),
            "GBK/GB18030 should appear in candidates: {:?}",
            result.candidates
        );
    }

    #[test]
    fn empty_returns_utf8() {
        let mut detector = ArchiveEncodingDetector::new();
        let result = detector.detect(&[]);
        assert_eq!(result.selected, "UTF-8");
        assert_eq!(result.confidence, 1.0);
    }

    // ── Fixture-based parametrized encoding detection tests ─────────────

    /// A single encoding test case.
    struct EncodingTestCase {
        label: &'static str,
        data: &'static [u8],
        expected: &'static [&'static str],
    }

    fn get_encoding_test_cases() -> Vec<EncodingTestCase> {
        vec![
            EncodingTestCase {
                label: "GBK",
                data: b"\xd6\xd0\xce\xc4\xce\xc4\xbc\xfe\xc3\xfb\xb2\xe2\xca\xd4.txt/\xd1\xb9\xcb\xf5\xb0\xfc\xcb\xb5\xc3\xf7\xce\xc4\xb5\xb5.doc",
                expected: &["GB18030", "GBK"],
            },
            EncodingTestCase {
                label: "Shift_JIS",
                data: b"\x93\xfa\x96\x7b\x8c\xea\x83\x74\x83\x40\x83\x43\x83\x8b\x96\xbc\x83\x65\x83\x58\x83\x67.txt/\x8e\x91\x97\xbf/\x89\xef\x8b\x63\x83\x81\x83\x82.docx",
                expected: &["Shift_JIS"],
            },
            EncodingTestCase {
                label: "EUC-KR",
                data: b"\xc7\xd1\xb1\xdb\xc6\xc4\xc0\xcf\xc0\xcc\xb8\xa7.txt/\xba\xb8\xb0\xed\xbc\xad_2024.hwp",
                expected: &["EUC-KR"],
            },
            EncodingTestCase {
                label: "Big5",
                data: b"\xc1\x63\xc5\xe9\xa4\xa4\xa4\xe5\xc0\xc9\xae\xd7\xa6W\xba\xd9.txt/\xb7\x7c\xc4\xb3\xb0O\xbf\xfd.doc",
                expected: &["Big5"],
            },
            EncodingTestCase {
                label: "UTF-8",
                data: "中文文件名测试.txt/日本語テスト.txt/한국어테스트.txt/English_File.txt".as_bytes(),
                expected: &["UTF-8"],
            },
        ]
    }

    #[test]
    fn parametrized_encoding_detection() {
        for case in get_encoding_test_cases() {
            let mut detector = ArchiveEncodingDetector::new();
            let result = detector.detect(case.data);

            let found = case.expected.iter().any(|enc| {
                result.selected == *enc || result.candidates.iter().any(|c| c.name == *enc)
            });

            assert!(
                found,
                "{}: expected one of {:?} — got selected='{}', candidates={:?}",
                case.label,
                case.expected,
                result.selected,
                result
                    .candidates
                    .iter()
                    .map(|c| &c.name)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[rstest]
    #[case::ascii("Hello, world! this is plain ASCII text.", "UTF-8")]
    #[case::gbk("GBK bytes", "GB18030,GBK")]
    #[case::sjis("Shift_JIS bytes", "Shift_JIS")]
    fn detect_single_encoding(#[case] label: &str, #[case] expected_csv: &str) {
        let data: &[u8] = match label {
            "GBK bytes" => b"\xC4\xE3\xBA\xC3\xCA\xC0\xBD\xE7",
            "Shift_JIS bytes" => b"\x93\xFA\x96{\x8C\xEA\x82\xCC\x83e\x83X\x83g",
            _ => b"Hello, world! this is plain ASCII text.",
        };

        let expected_list: Vec<&str> = expected_csv.split(',').collect();

        let mut detector = ArchiveEncodingDetector::new();
        let result = detector.detect(data);

        let found = expected_list
            .iter()
            .any(|enc| result.selected == *enc || result.candidates.iter().any(|c| c.name == *enc));

        assert!(
            found,
            "{label}: expected one of {expected_list:?} — got selected='{}', candidates={:?}",
            result.selected,
            result
                .candidates
                .iter()
                .map(|c| &c.name)
                .collect::<Vec<_>>()
        );
    }

    #[rstest]
    fn detector_is_reusable() {
        let mut detector = ArchiveEncodingDetector::new();

        // First detection
        let r1 = detector.detect("你好世界".as_bytes());
        assert_eq!(r1.selected, "UTF-8");

        // Second detection — detector should be reset internally
        let r2 =
            detector.detect(b"\x93\xFA\x96{\x8C\xEA\x82\xCC\x83e\x83X\x83g\x83t\x83@\x83C\x83\x8B");
        assert!(
            r2.candidates.iter().any(|c| c.name == "Shift_JIS"),
            "second detect: Shift_JIS should appear: {:?}",
            r2.candidates
        );
    }
}
