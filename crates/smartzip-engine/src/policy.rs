//! Business-container, scan-policy, and min-size gates.

use smartzip_scanner::{ScanMode, ScannerConfig};
pub(crate) fn full_root_scanner_config(requested: &ScannerConfig) -> ScannerConfig {
    ScannerConfig {
        mode: ScanMode::Deep,
        ..requested.clone()
    }
}
