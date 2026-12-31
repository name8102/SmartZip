//! Physical payloads are resolved on the authorized carrier. Only the opaque
//! identifier returns from a caller; never use caller-supplied slice bounds.
mod ranges;
use crate::{access::scan_with, CandidateSource, ExtractionCandidate};
use smartzip_archive::write::Version;
use smartzip_core::{ArchiveFormat, PayloadRef, Result, SmartZipError};
use smartzip_scanner::{EmbeddedArchiveFinding, EmbeddedScanner};
use std::{path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

pub(crate) fn stamp(path: &Path) -> Result<Version> {
    std::fs::metadata(path)
        .and_then(|m| Version::from_metadata(&m))
        .map_err(|e| SmartZipError::io(Some(path.to_owned()), e))
}

pub(crate) fn describe(
    path: &Path,
    version: &Version,
    findings: &[EmbeddedArchiveFinding],
) -> Result<Vec<PayloadRef>> {
    if stamp(path)? != *version {
        return Err(SmartZipError::StaleCatalog);
    }
    let invalid = || SmartZipError::EmbeddedArchiveAmbiguous {
        path: path.into(),
        count: findings.len(),
    };
    let spans = findings
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let end = match f.size {
                Some(size) => ranges::endpoint(f.offset, size).ok_or_else(invalid)?,
                None => findings
                    .get(i + 1)
                    .map_or(version.bytes, |next| next.offset),
            };
            Ok((f.offset, end))
        })
        .collect::<Result<Vec<_>>>()?;
    if !ranges::ordered(&spans, version.bytes) {
        return Err(invalid());
    }
    let source = identity(path, version)?;
    Ok(findings
        .iter()
        .zip(spans)
        .map(|(f, (start, end))| {
            // An unresolved archive cannot consume the next payload's directory.
            let size = if f.size.is_none() && end == version.bytes {
                None
            } else {
                Some(end - start)
            };
            let id = identifier(source.clone(), start, size, &f.format);
            PayloadRef {
                id,
                offset: start,
                size,
                format: f.format.clone(),
            }
        })
        .collect())
}

fn identity(path: &Path, version: &Version) -> Result<blake3::Hasher> {
    let mut source = blake3::Hasher::new_derive_key("SmartZip payload v2");
    source.update(
        std::path::absolute(path)
            .map_err(|e| SmartZipError::io(None, e))?
            .as_os_str()
            .as_encoded_bytes(),
    );
    source.update(&serde_json::to_vec(version).map_err(|_| SmartZipError::StaleCatalog)?);
    Ok(source)
}

fn identifier(
    mut hash: blake3::Hasher,
    offset: u64,
    size: Option<u64>,
    format: &ArchiveFormat,
) -> String {
    hash.update(&offset.to_le_bytes());
    hash.update(&size.unwrap_or(u64::MAX).to_le_bytes());
    hash.update(format.as_str().as_bytes());
    hash.finalize().to_hex().to_string()
}

/// Close the discovery → native listing race. Native reads subsequently
/// recheck the versioned catalog attached to each selected entry.
pub fn verify(path: &Path, choice: &PayloadRef) -> Result<()> {
    let actual = identifier(
        identity(path, &stamp(path)?)?,
        choice.offset,
        choice.size,
        &choice.format,
    );
    if actual == choice.id {
        Ok(())
    } else {
        Err(SmartZipError::StaleCatalog)
    }
}

pub(crate) fn resolve<'a>(choices: &'a [PayloadRef], id: &str) -> Result<&'a PayloadRef> {
    choices
        .iter()
        .find(|p| p.id == id)
        .ok_or(SmartZipError::StaleCatalog)
}

pub(crate) fn bind(
    mut candidate: ExtractionCandidate,
    payload: &PayloadRef,
) -> ExtractionCandidate {
    candidate.source = CandidateSource::EmbeddedFinding;
    candidate.embedded_offset = Some(payload.offset);
    candidate.embedded_size = payload.size;
    candidate.detected_format = Some(payload.format.clone());
    candidate
}

/// Shared by session and extraction. The engine has already checked authorization.
pub async fn selected(
    path: &Path,
    scanner: Arc<EmbeddedScanner>,
    id: &str,
    cancel: CancellationToken,
) -> Result<PayloadRef> {
    let choices = choices(path, scanner, cancel).await?;
    resolve(&choices, id).cloned()
}

pub async fn choices(
    path: &Path,
    scanner: Arc<EmbeddedScanner>,
    cancel: CancellationToken,
) -> Result<Vec<PayloadRef>> {
    let version = stamp(path)?;
    let findings = scan_with(path, scanner, cancel).await?;
    describe(path, &version, &findings)
}
