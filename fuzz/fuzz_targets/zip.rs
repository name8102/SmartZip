#![no_main]

use libfuzzer_sys::fuzz_target;
use smartzip_core::ArchiveFormat;
use smartzip_scanner::{Confidence, EmbeddedScanner, ScanMode, ScannerConfig};
use std::sync::LazyLock;

static SCANNER: LazyLock<EmbeddedScanner> = LazyLock::new(|| {
    EmbeddedScanner::new(ScannerConfig {
        mode: ScanMode::Deep,
        min_confidence: Confidence::Low,
        include_formats: vec![ArchiveFormat::Zip],
        ..Default::default()
    })
});

fuzz_target!(|data: &[u8]| {
    for entry in SCANNER.scan_bytes(data) {
        assert!(entry.offset < data.len() as u64);
        if let Some(size) = entry.size {
            assert!(size > 0 && size <= data.len() as u64 - entry.offset);
        }
    }
});
