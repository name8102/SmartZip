//! Embedded archive scanner backed by the `binwalk` crate.

use serde::{Deserialize, Serialize};
use smartzip_core::ArchiveFormat;
use std::fs;
use std::path::Path;

mod file_scan;
mod lzma;
mod rar;
#[cfg(test)]
mod scan_tests;
mod zip;

/// Minimum confidence threshold for scanner findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn from_binwalk(value: u8) -> Self {
        if value >= binwalk::signatures::common::CONFIDENCE_HIGH {
            Self::High
        } else if value >= binwalk::signatures::common::CONFIDENCE_MEDIUM {
            Self::Medium
        } else {
            Self::Low
        }
    }
}

/// Scanner depth/IO strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanMode {
    /// Scan only up to the configured limit. Suitable for default GUI usage.
    Fast,
    /// Search signatures thoroughly, including short signatures inside a file.
    Deep,
}

/// Scanner configuration used by CLI and GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannerConfig {
    pub mode: ScanMode,
    pub max_scan_bytes: Option<u64>,
    pub max_findings: usize,
    pub min_confidence: Confidence,
    pub include_formats: Vec<ArchiveFormat>,
}

impl Default for ScannerConfig {
    fn default() -> Self {
        Self {
            mode: ScanMode::Fast,
            max_scan_bytes: None,
            max_findings: usize::MAX,
            min_confidence: Confidence::Medium,
            include_formats: default_include_formats(),
        }
    }
}

/// One embedded archive finding in a scanned file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddedArchiveFinding {
    pub offset: u64,
    pub size: Option<u64>,
    pub format: ArchiveFormat,
    pub confidence: Confidence,
    pub description: String,
}

/// Engine construction does not imply a scan. Build only the requested mode.
pub struct EmbeddedScanner {
    config: ScannerConfig,
    compiled: std::sync::OnceLock<Compiled>,
}

struct Compiled {
    // Many physical patterns share the same parser and its complete magic table.
    signature_ids: Vec<usize>,
    binwalk: binwalk::Binwalk,
    overlap: usize,
    matcher: aho_corasick::AhoCorasick,
}

impl EmbeddedScanner {
    pub fn new(config: ScannerConfig) -> Self {
        Self {
            config,
            compiled: Default::default(),
        }
    }

    fn compiled(&self) -> &Compiled {
        self.compiled.get_or_init(|| Self::compile(&self.config))
    }

    fn compile(config: &ScannerConfig) -> Compiled {
        let include = if config.include_formats.is_empty() {
            None
        } else {
            Some(
                config
                    .include_formats
                    .iter()
                    .flat_map(format_to_binwalk_names)
                    .map(str::to_owned)
                    .collect(),
            )
        };

        let full_search = matches!(config.mode, ScanMode::Deep);
        let mut binwalk = binwalk::Binwalk::configure(None, None, include, None, None, full_search)
            .unwrap_or_else(|_| binwalk::Binwalk::new());

        let mut signature_ids: Vec<_> = (0..binwalk.patterns.len()).collect();
        if let Some(id) = binwalk
            .pattern_signature_table
            .iter()
            .find_map(|(id, s)| (s.name == "lzma").then_some(*id))
        {
            let mut seen: std::collections::HashSet<[u8; 5]> = binwalk
                .patterns
                .iter()
                .filter_map(|p| p.as_slice().try_into().ok())
                .collect();
            for magic in lzma::magic() {
                if seen.insert(magic) {
                    let magic = magic.to_vec();
                    signature_ids.push(id);
                    binwalk.patterns.push(magic);
                }
            }
        }

        let matcher = aho_corasick::AhoCorasick::new(&binwalk.patterns)
            .expect("built-in archive signatures form a valid matcher");
        Compiled {
            overlap: matcher.max_pattern_len().saturating_sub(1),
            signature_ids,
            binwalk,
            matcher,
        }
    }

    pub fn config(&self) -> &ScannerConfig {
        &self.config
    }

    /// Scan a byte slice that is already loaded by the caller.
    pub fn scan_limit(&self) -> Option<u64> {
        self.config.max_scan_bytes
    }

    /// Patterns used by the current scan policy. A streaming producer may
    /// use these as a negative filter, but a hit is not archive evidence.
    pub fn signature_patterns(&self) -> &[Vec<u8>] {
        &self.compiled().binwalk.patterns
    }

    pub fn scan_bytes(&self, data: &[u8]) -> Vec<EmbeddedArchiveFinding> {
        self.scan_reader(
            &mut std::io::Cursor::new(data),
            data.len() as u64,
            &|| false,
            file_scan::CHUNK,
        )
        .expect("reading an in-memory byte slice cannot fail")
    }

    /// Search the requested input extent using bounded reads and metadata walks.
    pub fn scan_path(
        &self,
        path: impl AsRef<Path>,
    ) -> std::io::Result<Vec<EmbeddedArchiveFinding>> {
        self.scan_path_cancellable(path, &|| false)
    }

    pub fn scan_path_cancellable(
        &self,
        path: impl AsRef<Path>,
        cancelled: &dyn Fn() -> bool,
    ) -> std::io::Result<Vec<EmbeddedArchiveFinding>> {
        let mut file = fs::File::open(path)?;
        let end = file.metadata()?.len();
        self.scan_open(&mut file, end, cancelled)
    }

    /// Scan an already authorized, optionally metered reader.
    pub fn scan_open(
        &self,
        reader: &mut (impl std::io::Read + std::io::Seek),
        end: u64,
        cancelled: &dyn Fn() -> bool,
    ) -> std::io::Result<Vec<EmbeddedArchiveFinding>> {
        self.scan_reader(reader, end, cancelled, file_scan::CHUNK)
    }

    /// Get file size without loading it.
    pub fn file_size(path: impl AsRef<Path>) -> std::io::Result<u64> {
        Ok(std::fs::metadata(path.as_ref())?.len())
    }
}

impl Default for EmbeddedScanner {
    fn default() -> Self {
        Self::new(ScannerConfig::default())
    }
}

pub fn default_include_formats() -> Vec<ArchiveFormat> {
    vec![
        ArchiveFormat::Zip,
        ArchiveFormat::SevenZip,
        ArchiveFormat::Rar,
        ArchiveFormat::Tar,
        ArchiveFormat::Gzip,
        ArchiveFormat::Bzip2,
        ArchiveFormat::Xz,
        ArchiveFormat::Cab,
        ArchiveFormat::Iso,
        ArchiveFormat::Dmg,
        ArchiveFormat::Zstd,
        ArchiveFormat::Lz4,
        ArchiveFormat::Lzma,
    ]
}

fn binwalk_name_to_format(name: &str) -> Option<ArchiveFormat> {
    match name {
        "zip" => Some(ArchiveFormat::Zip),
        "7zip" | "sevenzip" | "7z" => Some(ArchiveFormat::SevenZip),
        "rar" => Some(ArchiveFormat::Rar),
        "tar" | "tarball" => Some(ArchiveFormat::Tar),
        "gzip" => Some(ArchiveFormat::Gzip),
        "bzip2" => Some(ArchiveFormat::Bzip2),
        "xz" => Some(ArchiveFormat::Xz),
        "cab" => Some(ArchiveFormat::Cab),
        "iso9660" | "iso" => Some(ArchiveFormat::Iso),
        "dmg" => Some(ArchiveFormat::Dmg),
        "zstd" => Some(ArchiveFormat::Zstd),
        "lz4" => Some(ArchiveFormat::Lz4),
        "lzma" => Some(ArchiveFormat::Lzma),
        _ => None,
    }
}

fn format_to_binwalk_names(format: &ArchiveFormat) -> Vec<&'static str> {
    match format {
        ArchiveFormat::Zip => vec!["zip"],
        ArchiveFormat::SevenZip => vec!["7zip", "sevenzip", "7z"],
        ArchiveFormat::Rar => vec!["rar"],
        ArchiveFormat::Tar => vec!["tar", "tarball"],
        ArchiveFormat::Gzip => vec!["gzip"],
        ArchiveFormat::Bzip2 => vec!["bzip2"],
        ArchiveFormat::Xz => vec!["xz"],
        ArchiveFormat::Cab => vec!["cab"],
        ArchiveFormat::Iso => vec!["iso9660", "iso"],
        ArchiveFormat::Dmg => vec!["dmg"],
        ArchiveFormat::Zstd => vec!["zstd"],
        ArchiveFormat::Lz4 => vec!["lz4"],
        ArchiveFormat::Lzma => vec!["lzma"],
        ArchiveFormat::Unknown(_) => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn unlimited_scan_has_no_implicit_window_or_hard_cap() {
        let scanner = EmbeddedScanner::new(ScannerConfig {
            max_scan_bytes: None,
            ..Default::default()
        });
        assert_eq!(scanner.scan_limit(), None);
        let scanner = EmbeddedScanner::new(ScannerConfig {
            max_scan_bytes: Some(u64::MAX),
            ..Default::default()
        });
        assert_eq!(scanner.scan_limit(), Some(u64::MAX));
        let root = std::env::temp_dir().join(format!("smartzip-sparse-{}", std::process::id()));
        let file = fs::File::create(&root).unwrap();
        file.set_len(16 * 1024 * 1024 * 1024).unwrap();
        let scanner = EmbeddedScanner::new(ScannerConfig {
            max_scan_bytes: Some(4096),
            ..Default::default()
        });
        assert!(scanner.scan_path(&root).unwrap().is_empty());
        // Unlimited scanning now reaches EOF; keep that case representative
        // without making every unit-test run scan 16 GiB of sparse zeros.
        file.set_len(128 * 1024 * 1024 + 1).unwrap();
        let root_scanner = EmbeddedScanner::new(ScannerConfig {
            mode: ScanMode::Deep,
            max_scan_bytes: None,
            ..Default::default()
        });
        assert!(root_scanner.scan_path(&root).unwrap().is_empty());
        fs::remove_file(root).unwrap();
    }

    #[test]
    fn maps_known_binwalk_names() {
        assert_eq!(binwalk_name_to_format("zip"), Some(ArchiveFormat::Zip));
        assert_eq!(
            binwalk_name_to_format("7zip"),
            Some(ArchiveFormat::SevenZip)
        );
        assert_eq!(binwalk_name_to_format("unknown"), None);
    }

    #[test]
    fn confidence_uses_binwalk_constants() {
        use binwalk::signatures::common::*;
        assert_eq!(Confidence::from_binwalk(CONFIDENCE_LOW), Confidence::Low);
        assert_eq!(
            Confidence::from_binwalk(CONFIDENCE_MEDIUM),
            Confidence::Medium
        );
        assert_eq!(Confidence::from_binwalk(CONFIDENCE_HIGH), Confidence::High);
    }

    #[test]
    fn rar_beyond_scan_window_keeps_checked_header_without_inventing_size() {
        use std::io::Write;
        // Main headers with valid checksums; EOF is outside the 1 KiB window.
        let mut rar5 = b"Rar!\x1a\x07\x01\x00".to_vec();
        let main = [3, 1, 0, 0]; // size, type, header flags, archive flags
        rar5.extend_from_slice(&crc32fast::hash(&main).to_le_bytes());
        rar5.extend_from_slice(&main);
        let mut rar4 = b"Rar!\x1a\x07\x00".to_vec();
        let main = [0x73, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0];
        rar4.extend_from_slice(&(crc32fast::hash(&main) as u16).to_le_bytes());
        rar4.extend_from_slice(&main);

        for (header, end, crc_offset) in [
            (rar5, b"\x1d\x77\x56\x51\x03\x05\x04\x00".as_slice(), 8),
            (rar4, b"\xc4\x3d\x7b\x00\x40\x07\x00".as_slice(), 7),
        ] {
            let mut bytes = vec![0x42; 128];
            bytes.extend_from_slice(&header);
            bytes.resize(8192, 0);
            bytes.extend_from_slice(end);
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(&bytes).unwrap();
            let scanner = EmbeddedScanner::new(ScannerConfig {
                max_scan_bytes: Some(1024),
                ..ScannerConfig::default()
            });
            let findings = scanner.scan_path(file.path()).unwrap();
            let rar = findings
                .iter()
                .find(|f| f.format == ArchiveFormat::Rar)
                .unwrap();
            assert_eq!(rar.offset, 128);
            assert_eq!(rar.size, None, "the scan window is not archive EOF");
            assert_eq!(rar.confidence, Confidence::Medium);
            assert_eq!(scanner.scan_bytes(&bytes), findings);

            let full = EmbeddedScanner::default().scan_bytes(&bytes);
            assert_eq!(
                full[0].size, None,
                "padding with EOF bytes is not a valid block chain"
            );

            bytes[128 + crc_offset] ^= 1;
            assert!(
                scanner.scan_bytes(&bytes).is_empty(),
                "bad header CRC cannot restore confidence"
            );
        }
    }

    #[test]
    fn scanner_respects_empty_input() {
        let scanner = EmbeddedScanner::default();
        assert!(scanner.scan_bytes(&[]).is_empty());
    }

    #[test]
    fn scan_path_respects_max_scan_bytes() {
        let root =
            std::env::temp_dir().join(format!("smartzip-scanner-limit-{}", std::process::id()));
        let payload_path = root.join("payload.bin");
        fs::create_dir_all(&root).unwrap();

        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tests")
            .join("fixtures")
            .join("enc_utf8.zip");
        let mut payload = vec![0_u8; 4096];
        payload.extend_from_slice(&fs::read(fixture).unwrap());
        fs::write(&payload_path, payload).unwrap();

        let limited_scanner = EmbeddedScanner::new(ScannerConfig {
            max_scan_bytes: Some(1024),
            min_confidence: Confidence::Low,
            ..ScannerConfig::default()
        });
        let full_scanner = EmbeddedScanner::new(ScannerConfig {
            max_scan_bytes: Some(8192),
            min_confidence: Confidence::Low,
            ..ScannerConfig::default()
        });

        let limited = limited_scanner.scan_path(&payload_path).unwrap();
        let full = full_scanner.scan_path(&payload_path).unwrap();

        assert!(
            limited.is_empty(),
            "signature past max_scan_bytes should be skipped"
        );
        assert!(
            full.iter()
                .any(|finding| finding.format == ArchiveFormat::Zip),
            "scanner should find the zip signature once the read limit includes it"
        );

        let _ = fs::remove_dir_all(root);
    }
}
