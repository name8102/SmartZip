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

fn describe(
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

/// One authorized scan, including inferred end bounds for non-final payloads.
/// Consumers choose a root here rather than applying the same index to every
/// finding, or inferring a different range from the native listing.
#[derive(Default)]
pub(crate) struct Discovery {
    pub(crate) length: u64,
    pub(crate) findings: Vec<EmbeddedArchiveFinding>,
    pub(crate) payloads: Vec<PayloadRef>,
}

impl Discovery {
    pub async fn scan(
        path: &Path,
        scanner: Arc<EmbeddedScanner>,
        budget: Arc<smartzip_sdk::scan::ReadBudget>,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let version = stamp(path)?;
        let mut findings = scan_with(path, scanner, budget, cancel).await?;
        let payloads = describe(path, &version, &findings)?;
        for (finding, payload) in findings.iter_mut().zip(&payloads) {
            finding.size = payload.size;
        }
        Ok(Self {
            length: version.bytes,
            findings,
            payloads,
        })
    }

    /// None is only possible for direct inputs without a scanner finding.
    pub fn single(&self, id: Option<&str>) -> Result<Option<&PayloadRef>> {
        if let Some(id) = id {
            return self
                .payloads
                .iter()
                .find(|p| p.id == id)
                .map(Some)
                .ok_or(SmartZipError::StaleCatalog);
        }
        match self.payloads.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            _ => Err(SmartZipError::PayloadRequired {
                payloads: self.payloads.clone(),
            }),
        }
    }
}

pub(crate) fn bind(
    mut candidate: ExtractionCandidate,
    payload: &PayloadRef,
    length: u64,
    explicit: bool,
) -> ExtractionCandidate {
    if explicit || payload.offset != 0 || payload.size.is_some_and(|size| size != length) {
        candidate.source = CandidateSource::EmbeddedFinding;
        candidate.embedded_offset = Some(payload.offset);
        candidate.embedded_size = payload.size;
    }
    candidate.detected_format = Some(payload.format.clone());
    candidate
}

/// Native decoders may silently ignore a prefix or trailer. TAR decoders
/// can even count arbitrary trailing records as padding. Check the structure
/// before taking the native directory as the only root in those cases.
pub(crate) fn needs_discovery(listing: &smartzip_archive::ArchiveListing, length: u64) -> bool {
    let physical = &listing.physical;
    listing.format == Some(ArchiveFormat::Tar)
        || physical.offset.is_some_and(|offset| offset != 0)
        || physical.tail_size.is_some_and(|tail| tail != 0)
        || physical.size.is_some_and(|size| size < length)
}

/// Open one catalog on caller-authorized volumes. A direct native open is a
/// fast path, never permission to choose the last directory of a carrier.
pub async fn open_session(
    mut options: smartzip_archive::session::OpenOptions,
    requested: Option<&str>,
    cancel: CancellationToken,
) -> Result<smartzip_archive::session::ArchiveSession> {
    use smartzip_archive::session::ArchiveSession;
    if !options.input.volumes.is_empty() {
        if requested.is_some() {
            return Err(SmartZipError::StaleCatalog);
        }
        return ArchiveSession::open(options, cancel).await;
    }
    let path = options.input.path.clone();
    let version = stamp(&path)?;
    let opened = if requested.is_none() {
        let initial = ArchiveSession::open(options.clone(), cancel.clone()).await;
        let inspect = match &initial {
            Ok(session) => needs_discovery(session.listing(), version.bytes),
            Err(SmartZipError::BackendProtocolError { backend, .. }) => {
                backend == "native-name-view"
            }
            Err(e) => matches!(
                e,
                SmartZipError::UnsupportedFormat { .. }
                    | SmartZipError::UnsupportedContainer { .. }
                    | SmartZipError::CorruptedArchive { .. }
                    | SmartZipError::PasswordRequired { .. }
                    | SmartZipError::PasswordIndeterminate { .. }
                    | SmartZipError::WrongPassword { .. }
            ),
        };
        if !inspect {
            return initial;
        }
        Some(initial)
    } else {
        None
    };
    let scanner =
        EmbeddedScanner::new(crate::policy::full_root_scanner_config(&Default::default()));
    let discovery =
        Discovery::scan(&path, Arc::new(scanner), Default::default(), cancel.clone()).await?;
    if version != stamp(&path)? {
        return Err(SmartZipError::StaleCatalog);
    }
    let Some(choice) = discovery.single(requested)? else {
        return opened.ok_or(SmartZipError::StaleCatalog)?;
    };
    let session = match opened {
        Some(Ok(session))
            if choice.offset == 0 && choice.size.unwrap_or(version.bytes) == version.bytes =>
        {
            session
        }
        _ => {
            options.input.offset = choice.offset;
            options.input.length = choice.size;
            options.format = Some(choice.format.clone());
            ArchiveSession::open(options, cancel).await?
        }
    };
    verify(&path, choice)?;
    session.validate()?;
    Ok(session)
}
