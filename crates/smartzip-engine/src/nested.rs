//! Shared archive identity and simple filename handling.
use smartzip_core::{ArchiveFormat, ArchiveInput};
use std::path::{Path, PathBuf};

use crate::ExtractionCandidate;

pub(crate) fn archive_output_name(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let lower = name.to_ascii_lowercase();
    for suffix in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".7z.001", ".zip.001",
    ] {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return PathBuf::from(&name[..name.len() - suffix.len()]);
        }
    }
    path.file_stem()
        .filter(|s| !s.is_empty())
        .unwrap_or(std::ffi::OsStr::new("archive"))
        .into()
}

pub(crate) fn archive_input(candidate: &ExtractionCandidate) -> ArchiveInput {
    let offset = candidate.embedded_offset.unwrap_or(0);
    let length = candidate.embedded_size.or_else(|| {
        (offset > 0 && candidate.detected_format == Some(ArchiveFormat::Zip))
            .then(|| {
                crate::embedded_zip::detect_zip_end(&candidate.path, offset)
                    .ok()
                    .flatten()
            })
            .flatten()
            .map(|end| end - offset)
    });
    ArchiveInput {
        path: candidate.path.clone(),
        offset,
        length,
        volumes: Default::default(),
    }
}
pub fn format_from_extension(path: impl AsRef<std::path::Path>) -> Option<ArchiveFormat> {
    let extension = path
        .as_ref()
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();

    match extension.as_str() {
        "zip" | "cbz" => Some(ArchiveFormat::Zip),
        "7z" | "cb7" => Some(ArchiveFormat::SevenZip),
        "rar" | "cbr" => Some(ArchiveFormat::Rar),
        "tar" => Some(ArchiveFormat::Tar),
        "gz" | "gzip" | "tgz" => Some(ArchiveFormat::Gzip),
        "bz2" | "bzip2" | "tbz2" | "tbz" => Some(ArchiveFormat::Bzip2),
        "xz" | "txz" => Some(ArchiveFormat::Xz),
        "wim" | "swm" | "esd" => Some(ArchiveFormat::Unknown("wim".into())),
        "cab" => Some(ArchiveFormat::Cab),
        "iso" => Some(ArchiveFormat::Iso),
        "dmg" => Some(ArchiveFormat::Dmg),
        "zst" | "zstd" | "tzst" => Some(ArchiveFormat::Zstd),
        "lz4" => Some(ArchiveFormat::Lz4),
        "lzma" => Some(ArchiveFormat::Lzma),
        _ => None,
    }
}
