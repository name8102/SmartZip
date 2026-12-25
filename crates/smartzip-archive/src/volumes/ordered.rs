//! Ordered, explicit volume selections. No directory enumeration or filename
//! aliases are created; the input map is the complete native read authority.
use super::*;
use crate::volume_probe::{probe_volume_structure, VolumeProbeResult};
use smartzip_core::{ArchiveInput, SmartZipError};
use std::collections::HashSet;

#[derive(Clone, Debug)]
pub struct OrderedVolumes {
    pub observed: VolumeSet,
    pub expected_volume_count: Option<u32>,
    pub expected_logical_size: Option<u64>,
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, detail.into())
}

impl OrderedVolumes {
    /// Include the first part. Structural problems are retained for diagnostics
    /// and recovery; ordinary reads require a complete, unchanged selection.
    pub fn ordered(paths: Vec<PathBuf>) -> io::Result<Self> {
        if !(2..=100_000).contains(&paths.len()) {
            return Err(invalid("select between 2 and 100000 archive parts"));
        }
        let mut seen_paths = HashSet::new();
        let mut seen_ids = HashSet::new();
        let mut snapshots = Vec::with_capacity(paths.len());
        let mut total = 0_u64;
        for (ordinal, path) in paths.into_iter().enumerate() {
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(invalid(format!(
                    "not a regular archive part: {}",
                    path.display()
                )));
            }
            let path = fs::canonicalize(path)?;
            let snapshot = VolumeMember::snapshot(path.clone(), ordinal as u32 + 1)?;
            if !seen_paths.insert(path.clone())
                || snapshot.identity.is_some_and(|id| !seen_ids.insert(id))
            {
                return Err(invalid(format!(
                    "duplicate archive part: {}",
                    path.display()
                )));
            }
            total = total
                .checked_add(snapshot.size)
                .ok_or_else(|| invalid("archive length overflow"))?;
            snapshots.push(snapshot);
        }
        let mut observed = VolumeSet {
            family: VolumeFamily::ByteSplit,
            format: None,
            entrypoint: snapshots[0].path.clone(),
            members: snapshots,
            missing: vec![],
            unreadable: vec![],
            issues: vec![],
            ambiguous: false,
        };
        let mut reader = VolumeReader::new(&observed)?;
        let mut head = vec![0; total.min(512) as usize];
        reader.read_exact(&mut head)?;
        let format = signature_bytes(&head).ok_or_else(|| {
            invalid("first part has no recognized archive signature; check the part order")
        })?;
        let members = &observed.members;
        let mut issues = Vec::new();
        for part in members {
            if part.size == 0 {
                issues.push(format!("empty archive part: {}", part.path.display()));
            }
        }
        let mut family = VolumeFamily::ByteSplit;
        let mut expected_volume_count = None;
        let mut expected_logical_size = None;
        let mut entrypoint = members[0].path.clone();
        match format {
            ArchiveFormat::SevenZip => {
                if head.len() < 32
                    || crc32fast::hash(&head[12..32])
                        != u32::from_le_bytes(head[8..12].try_into().unwrap())
                {
                    issues.push("missing or damaged 7z start header".into());
                } else {
                    let extent = 32_u64
                        .checked_add(u64::from_le_bytes(head[12..20].try_into().unwrap()))
                        .and_then(|n| {
                            n.checked_add(u64::from_le_bytes(head[20..28].try_into().unwrap()))
                        })
                        .ok_or_else(|| invalid("7z logical length overflow"))?;
                    expected_logical_size = Some(extent);
                    if total != extent {
                        issues.push(format!("7z requires {extent} bytes, selected {total} bytes; check missing or extra parts"));
                    }
                }
            }
            ArchiveFormat::Zip => {
                let last = &members.last().unwrap().path;
                if let VolumeProbeResult::MultiVolume(probe) = probe_volume_structure(last) {
                    expected_volume_count = probe
                        .expected_volume_count
                        .filter(|n| probe.format == ArchiveFormat::Zip && *n > 1);
                }
                if head.starts_with(b"PK\x07\x08") || expected_volume_count.is_some() {
                    family = VolumeFamily::ZipSplit;
                    entrypoint = last.clone();
                    match expected_volume_count {
                        Some(n) if n as usize != members.len() => issues.push(format!(
                            "ZIP requires {n} disks, selected {}",
                            members.len()
                        )),
                        None => {
                            issues.push("missing ZIP end disk or damaged disk directory".into())
                        }
                        _ => {}
                    }
                } else {
                    if !complete_byte_zip(&mut reader) {
                        issues.push("missing or invalid ZIP central directory; check part order and completeness".into());
                    }
                }
            }
            ArchiveFormat::Rar => {
                if matches!(
                    probe_volume_structure(&entrypoint),
                    VolumeProbeResult::MultiVolume(_)
                ) {
                    family = VolumeFamily::RarPart;
                    for (index, m) in members.iter().enumerate() {
                        match probe_volume_structure(&m.path) {
                            VolumeProbeResult::MultiVolume(p)
                            | VolumeProbeResult::PossiblyMultiVolume(p)
                                if p.format == ArchiveFormat::Rar
                                    && p.logical_volume_index
                                        .is_none_or(|i| i as usize == index) => {}
                            _ => issues.push(format!(
                                "unexpected RAR volume at position {}: {}",
                                index + 1,
                                m.path.display()
                            )),
                        }
                    }
                }
            }
            _ => {}
        }
        observed.family = family;
        observed.format = Some(format);
        observed.entrypoint = entrypoint;
        observed.issues = issues;
        Ok(Self {
            observed,
            expected_volume_count,
            expected_logical_size,
        })
    }

    pub fn input(&self) -> ArchiveInput {
        let entry = &self.observed.entrypoint;
        let format = self
            .observed
            .format
            .as_ref()
            .map_or("bin", ArchiveFormat::as_str);
        let stem = entry.file_stem().and_then(|v| v.to_str()).filter(|s| {
            !s.is_empty()
                && *s != "."
                && *s != ".."
                && entry
                    .extension()
                    .is_some_and(|e| e.as_encoded_bytes().iter().all(u8::is_ascii_digit))
        });
        let stream_name = stem
            .map(str::to_owned)
            .unwrap_or_else(|| format!("payload.{format}"));
        let volumes = self
            .observed
            .members
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let n = i + 1;
                let name = match self.observed.family {
                    VolumeFamily::ZipSplit if n == self.observed.members.len() => {
                        "payload.zip".into()
                    }
                    VolumeFamily::ZipSplit => format!("payload.z{n:02}"),
                    VolumeFamily::RarPart | VolumeFamily::RarLegacy => {
                        format!("payload.part{n:02}.rar")
                    }
                    _ => format!("{stream_name}.{n:03}"),
                };
                (name, m.path.clone())
            })
            .collect();
        ArchiveInput {
            path: entry.clone(),
            offset: 0,
            length: None,
            volumes,
        }
    }
}

/// Standard names give an order independent of the primary selected disk.
/// Arbitrary names are accepted only in the order explicitly supplied.
fn arrange(paths: &mut [PathBuf]) -> smartzip_core::Result<()> {
    let names: Option<Vec<_>> = paths
        .iter()
        .map(|p| p.file_name()?.to_str().and_then(parse_name))
        .collect();
    let Some(names) = names else {
        return Ok(());
    };
    let base = &names[0];
    if !names
        .iter()
        .all(|n| n.stem == base.stem && n.family == base.family)
    {
        return Ok(());
    }
    let mut numbers: Vec<_> = names.iter().map(|n| n.number).collect();
    numbers.sort_unstable();
    for (i, number) in numbers.iter().enumerate() {
        let expected = if base.family == VolumeFamily::ZipSplit && i + 1 == numbers.len() {
            u32::MAX
        } else {
            base.start() + i as u32
        };
        if i > 0 && numbers[i - 1] == *number {
            return Err(SmartZipError::AmbiguousVolumes {
                path: paths[0].clone(),
                detail: "duplicate disk number".into(),
            });
        }
        if *number != expected {
            return Err(SmartZipError::IncompleteVolumes {
                path: paths[0].clone(),
                detail: format!("expected {}", base.member_name(expected)),
            });
        }
    }
    paths.sort_by_cached_key(|p| {
        p.file_name()
            .and_then(|s| s.to_str())
            .and_then(parse_name)
            .map(|n| n.number)
    });
    Ok(())
}

pub(crate) fn authorized(mut paths: Vec<PathBuf>) -> smartzip_core::Result<ArchiveInput> {
    let first = paths
        .first()
        .ok_or_else(|| SmartZipError::io(None, invalid("empty volume selection")))?
        .clone();
    if paths.len() > 1 {
        arrange(&mut paths)?;
        let selected = OrderedVolumes::ordered(paths)
            .map_err(|e| SmartZipError::io(Some(first.clone()), e))?;
        if !selected.observed.issues.is_empty() {
            return Err(SmartZipError::IncompleteVolumes {
                path: first,
                detail: selected.observed.issues.join("; "),
            });
        }
        return Ok(selected.input());
    }
    if !fs::symlink_metadata(&first)
        .map_err(|e| SmartZipError::io(Some(first.clone()), e))?
        .is_file()
    {
        return Err(SmartZipError::io(
            Some(first),
            invalid("expected a regular file"),
        ));
    }
    let probe = probe_volume_structure(&first);
    let name = first
        .file_name()
        .and_then(|v| v.to_str())
        .and_then(parse_name);
    let missing = matches!(probe, VolumeProbeResult::MultiVolume(_))
        || (signature_format(&first) == Some(ArchiveFormat::Zip) && {
            let mut magic = [0u8; 4];
            File::open(&first)
                .and_then(|mut file| file.read_exact(&mut magic))
                .is_ok()
                && magic == *b"PK\x07\x08"
        })
        || name.is_some_and(|n| match n.family {
            VolumeFamily::ZipSplit => n.number != u32::MAX,
            VolumeFamily::RarPart => !matches!(probe, VolumeProbeResult::Standalone(_)),
            VolumeFamily::RarLegacy => n.number != 0,
            VolumeFamily::ByteSplit => {
                n.number != 1
                    || matches!(probe, VolumeProbeResult::PossiblyMultiVolume(_))
                    || signature_format(&first).is_none()
            }
            _ => false,
        });
    if missing {
        return Err(SmartZipError::IncompleteVolumes {
            path: first,
            detail: "one part is not a complete archive".into(),
        });
    }
    Ok(ArchiveInput {
        path: first,
        offset: 0,
        length: None,
        volumes: Default::default(),
    })
}

pub(crate) fn local(path: &Path) -> smartzip_core::Result<ArchiveInput> {
    let set = VolumeSet::collect(path).map_err(|e| SmartZipError::io(Some(path.to_owned()), e))?;
    if set.ambiguous {
        return Err(SmartZipError::AmbiguousVolumes {
            path: path.to_owned(),
            detail: set.issues.join("; "),
        });
    }
    if let Some(missing) = set.missing.first().or_else(|| set.unreadable.first()) {
        return Err(SmartZipError::IncompleteVolumes {
            path: path.to_owned(),
            detail: format!("missing or unreadable {}", missing.display()),
        });
    }
    authorized(set.paths())
}

/// Validate a single-disk ZIP across byte boundaries without loading entries.
pub fn complete_byte_zip(reader: &mut (impl Read + Seek)) -> bool {
    fn inspect(reader: &mut (impl Read + Seek)) -> Option<()> {
        let total = reader.seek(SeekFrom::End(0)).ok()?;
        let end = total.min(65535 + 22 + 20);
        reader.seek(SeekFrom::Start(total - end)).ok()?;
        let mut bytes = vec![0; end as usize];
        reader.read_exact(&mut bytes).ok()?;
        let pos = (0..bytes.len().saturating_sub(21)).rev().find(|&i| {
            bytes[i..].starts_with(b"PK\x05\x06")
                && i + 22 + u16::from_le_bytes([bytes[i + 20], bytes[i + 21]]) as usize
                    == bytes.len()
        })?;
        let u32at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let u64at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let record = &bytes[pos..];
        if u32at(record, 4) != 0 {
            return None;
        }
        let mut start = u32at(record, 16) as u64;
        let mut length = u32at(record, 12) as u64;
        let mut expected_end = total - end + pos as u64;
        let mut count = u16::from_le_bytes([record[10], record[11]]) as u64;
        if start == u32::MAX as u64 || length == u32::MAX as u64 || count == u16::MAX as u64 {
            let locator = &bytes[pos.checked_sub(20)?..pos];
            if !locator.starts_with(b"PK\x06\x07") || u32at(locator, 16) != 1 {
                return None;
            }
            expected_end = u64at(locator, 8);
            reader.seek(SeekFrom::Start(expected_end)).ok()?;
            let mut zip64 = [0u8; 56];
            reader.read_exact(&mut zip64).ok()?;
            if !zip64.starts_with(b"PK\x06\x06") || u64at(&zip64, 16) != 0 {
                return None;
            }
            count = u64at(&zip64, 32);
            length = u64at(&zip64, 40);
            start = u64at(&zip64, 48);
        }
        if start.checked_add(length)? != expected_end {
            return None;
        }
        if count == 0 {
            return (start == 0 && length == 0).then_some(());
        }
        reader.seek(SeekFrom::Start(start)).ok()?;
        let mut signature = [0; 4];
        reader.read_exact(&mut signature).ok()?;
        (signature == *b"PK\x01\x02").then_some(())
    }
    inspect(reader).is_some()
}
