//! Associate EOCD records with the current archive, not an entry's inner ZIP.

/// PKWARE APPNOTE 4.4.5, including the deprecated Zstandard ID 20.
/// Recognizing a container is independent of the selected backend's codecs.
fn compression_method(method: u16) -> bool {
    matches!(method, 0..=6 | 8..=10 | 12 | 14 | 16 | 18..=20 | 93..=98)
}

pub(super) fn local_header_size(data: &[u8]) -> Option<usize> {
    data.get(..30)?;
    data.starts_with(b"PK\x03\x04").then_some(())?;
    Some(30 + u16_at(data, 26)? as usize + u16_at(data, 28)? as usize)
}

pub(super) fn valid_local_header(data: &[u8]) -> bool {
    checked_local_header(data).is_some()
}

fn checked_local_header(data: &[u8]) -> Option<()> {
    let end = local_header_size(data)?;
    // Keep reserved flag bits out, but allow bit 14 (alternate streams).
    let flags = u16_at(data, 6)?;
    if flags & 0x9780 != 0 {
        return None;
    }
    let method = u16_at(data, 8)?;
    if method != 99 {
        return compression_method(method).then_some(());
    }
    // Method 99 alone is not sufficient evidence: validate the AES metadata.
    if flags & 1 == 0 {
        return None;
    }
    let mut extra = data.get(30 + u16_at(data, 26)? as usize..end)?;
    while !extra.is_empty() {
        let id = u16_at(extra, 0)?;
        let size = u16_at(extra, 2)? as usize;
        let value = extra.get(4..4 + size)?;
        if id == 0x9901 {
            return (matches!(u16_at(value, 0)?, 1 | 2)
                && value.get(2..4)? == b"AE"
                && matches!(value.get(4)?, 1..=3)
                && compression_method(u16_at(value, 5)?))
            .then_some(());
        }
        extra = extra.get(4 + size..)?;
    }
    None
}

pub(super) fn checked_file_size(
    input: &mut crate::file_scan::Input<'_>,
    start: u64,
) -> Option<u64> {
    // A conventional terminal ZIP proves its extent from metadata alone:
    // one contiguous run of local records, then its complete directory and
    // EOCD. A directory that merely refers to the start does not prove this;
    // the apparent end could belong to a ZIP stored inside a member.
    if !input.zip_eocds_indexed() {
        if let Some(end) = input
            .end
            .checked_sub(22)
            .filter(|&eocd| eocd >= start)
            .and_then(|eocd| check_file_directory(input, start, eocd, true))
        {
            return Some(end - start);
        }
    }
    let offsets = input.zip_eocds();
    let first = offsets.partition_point(|&offset| offset < start);
    offsets[first..]
        .iter()
        .find_map(|&eocd| check_file_directory(input, start, eocd, false).map(|end| end - start))
}

fn check_file_directory(
    input: &mut crate::file_scan::Input<'_>,
    start: u64,
    eocd: u64,
    contiguous: bool,
) -> Option<u64> {
    let header = input.read(eocd, 22)?;
    if !header.starts_with(b"PK\x05\x06") || u16_at(&header, 4)? != 0 || u16_at(&header, 6)? != 0 {
        return None;
    }
    let end = eocd.checked_add(22 + u16_at(&header, 20)? as u64)?;
    if end > input.end {
        return None;
    }
    let mut count = u16_at(&header, 10)? as u64;
    let mut size = u32_at(&header, 12)? as u64;
    let mut offset = u32_at(&header, 16)? as u64;
    let mut directory_end = eocd;
    // Some writers emit ZIP64 end records even when all legacy fields fit.
    // The central directory then ends before the ZIP64 record, not the EOCD.
    if let Some(locator) = eocd
        .checked_sub(20)
        .and_then(|at| input.read(at, 20))
        .filter(|record| record.starts_with(b"PK\x06\x07"))
    {
        let locator_position = eocd - 20;
        let declared = u64_at(&locator, 8)?;
        let mut record = None;
        for position in [
            start.checked_add(declared),
            Some(declared),
            locator_position.checked_sub(56),
        ]
        .into_iter()
        .flatten()
        {
            let Some(header) = input.read(position, 56) else {
                continue;
            };
            if header.starts_with(b"PK\x06\x06")
                && position.checked_add(u64_at(&header, 4)?)?.checked_add(12)? == locator_position
            {
                record = Some((position, header));
                break;
            }
        }
        let (position, header) = record?;
        if u32_at(&header, 16)? != 0
            || u32_at(&header, 20)? != 0
            || u64_at(&header, 24)? != u64_at(&header, 32)?
        {
            return None;
        }
        count = u64_at(&header, 32)?;
        size = u64_at(&header, 40)?;
        offset = u64_at(&header, 48)?;
        directory_end = position;
    } else if u16_at(&header, 8)? as u64 != count {
        return None;
    }
    if count == 0 || count > size / 46 {
        return None;
    }
    let directory_start = directory_end.checked_sub(size)?;
    if directory_start < start {
        return None;
    }
    let adjustment = directory_start as i128 - offset as i128;
    if contiguous && adjustment != 0 && adjustment != start as i128 {
        return None;
    }
    let mut cursor = directory_start;
    let mut references_start = false;
    let mut next_local = start;
    let mut descriptor = None;
    for _ in 0..count {
        let entry = input.read(cursor, 46)?;
        if !entry.starts_with(b"PK\x01\x02") {
            return None;
        }
        let name_size = u16_at(&entry, 28)? as usize;
        let extra_size = u16_at(&entry, 30)? as usize;
        let record_end = cursor
            .checked_add(46 + name_size as u64 + extra_size as u64 + u16_at(&entry, 32)? as u64)?;
        if record_end > directory_end {
            return None;
        }
        let name_extra = input.read(cursor + 46, name_size + extra_size)?;
        let (name, extra) = name_extra.split_at(name_size);
        let local = u64::try_from(local_offset(&entry, extra)? as i128 + adjustment).ok()?;
        if local < start
            || local >= directory_start
            || (contiguous && !record_ends_at(input, next_local, descriptor, local)?)
        {
            return None;
        }
        let local_header = input.read(local, 30 + name_size)?;
        if !local_header.starts_with(b"PK\x03\x04")
            || u16_at(&local_header, 26)? as usize != name_size
            || &local_header[30..] != name
        {
            return None;
        }
        if contiguous {
            let local_extra_size = u16_at(&local_header, 28)? as usize;
            let packed = packed_size(&entry, 20, extra)?;
            let extra_start = local.checked_add(30 + name_size as u64)?;
            next_local = extra_start
                .checked_add(local_extra_size as u64)?
                .checked_add(packed)?;
            descriptor = if (u16_at(&local_header, 6)? | u16_at(&entry, 8)?) & 8 != 0 {
                Some(packed)
            } else {
                let local_extra = if u32_at(&local_header, 18)? == u32::MAX {
                    input.read(extra_start, local_extra_size)?
                } else {
                    Vec::new()
                };
                if packed_size(&local_header, 18, &local_extra)? != packed {
                    return None;
                }
                None
            };
            if next_local > directory_start {
                return None;
            }
        }
        references_start |= local == start;
        cursor = record_end;
    }
    (references_start
        && cursor == directory_end
        && (!contiguous || record_ends_at(input, next_local, descriptor, directory_start)?))
    .then_some(end)
}

// Streaming writers may use classic and ZIP64 descriptors in the same
// archive, even when the packed size fits in 32 bits. Use the physical gap.
fn record_ends_at(
    input: &mut crate::file_scan::Input<'_>,
    end: u64,
    descriptor: Option<u64>,
    next: u64,
) -> Option<bool> {
    let Some(packed) = descriptor else {
        return Some(end == next);
    };
    let len = next.checked_sub(end)?;
    if !matches!(len, 12 | 16 | 20 | 24) {
        return None;
    }
    Some(descriptor_size(&input.read(end, len as usize)?) == Some(packed))
}

fn descriptor_size(bytes: &[u8]) -> Option<u64> {
    let body = match bytes.len() {
        16 | 24 => bytes.strip_prefix(b"PK\x07\x08")?,
        12 | 20 => bytes,
        _ => return None,
    };
    if body.len() == 12 {
        Some(u32_at(body, 4)? as u64)
    } else {
        u64_at(body, 4)
    }
}

// A damaged directory may leave every local file header as a separate
// medium-confidence finding. Detect exact record adjacency without claiming
// the whole archive is valid or suppressing a separately verified payload.
pub(super) fn follows(
    input: &mut crate::file_scan::Input<'_>,
    previous: u64,
    next: u64,
) -> Option<bool> {
    let header = input.read(previous, 30)?;
    let data = previous.checked_add(local_header_size(&header)? as u64)?;
    let span = next.checked_sub(data)?;
    if u16_at(&header, 6)? & 8 == 0 {
        let extra_size = u16_at(&header, 28)? as usize;
        let extra = input.read(data - extra_size as u64, extra_size)?;
        return Some(packed_size(&header, 18, &extra)? == span);
    }
    let n = span.min(24);
    let tail = input.read(next - n, n as usize)?;
    Some(
        [12, 16, 20, 24].into_iter().any(|len| {
            n >= len && descriptor_size(&tail[(n - len) as usize..]) == Some(span - len)
        }),
    )
}

#[cfg(test)]
fn checked_size(data: &[u8]) -> Option<usize> {
    let mut reader = std::io::Cursor::new(data);
    let mut input = crate::file_scan::Input::new(&mut reader, data.len() as u64, &|| false);
    checked_file_size(&mut input, 0).and_then(|size| usize::try_from(size).ok())
}

fn local_offset(entry: &[u8], extra: &[u8]) -> Option<u64> {
    let offset = u32_at(entry, 42)?;
    if offset != u32::MAX {
        return Some(offset as u64);
    }
    let position = usize::from(u32_at(entry, 24)? == u32::MAX) * 8
        + usize::from(u32_at(entry, 20)? == u32::MAX) * 8;
    u64_at(zip64(extra)?, position)
}

fn packed_size(entry: &[u8], at: usize, extra: &[u8]) -> Option<u64> {
    let size = u32_at(entry, at)?;
    if size != u32::MAX {
        return Some(size as u64);
    }
    let position = usize::from(u32_at(entry, at + 4)? == u32::MAX) * 8;
    u64_at(zip64(extra)?, position)
}

fn zip64(mut extra: &[u8]) -> Option<&[u8]> {
    while !extra.is_empty() {
        let id = u16_at(extra, 0)?;
        let size = u16_at(extra, 2)? as usize;
        let value = extra.get(4..4 + size)?;
        if id == 1 {
            return Some(value);
        }
        extra = extra.get(4 + size..)?;
    }
    None
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}
fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}
fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        data.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};

    #[test]
    fn defined_compression_methods_and_alternate_stream_flag_are_valid_headers() {
        let mut header = vec![0; 30];
        header[..4].copy_from_slice(b"PK\x03\x04");
        header[7] = 0x40;
        for method in [0u16, 8, 16, 20, 93, 94, 95, 96, 97, 98] {
            header[8..10].copy_from_slice(&method.to_le_bytes());
            assert!(valid_local_header(&header), "method {method}");
        }
        for method in [7u16, 11, 13, 15, 17, 99, 65535] {
            header[8..10].copy_from_slice(&method.to_le_bytes());
            assert!(!valid_local_header(&header), "method {method}");
        }
    }

    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, contents) in entries {
            writer
                .start_file(
                    *name,
                    ::zip::write::SimpleFileOptions::default()
                        .compression_method(::zip::CompressionMethod::Stored),
                )
                .unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn prefixed_writer_offsets_are_normalized_after_carving() {
        let prefix = vec![0; 317];
        let mut cursor = Cursor::new(prefix.clone());
        cursor.set_position(prefix.len() as u64);
        let mut writer = ::zip::ZipWriter::new(cursor);
        writer
            .start_file("file.txt", ::zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"payload").unwrap();
        let data = writer.finish().unwrap().into_inner();
        assert_eq!(
            checked_size(&data[prefix.len()..]),
            Some(data.len() - prefix.len())
        );
    }

    #[test]
    fn inner_directory_with_shifted_offsets_cannot_end_outer_archive() {
        let mut inner = archive(&[("inside.txt", b"inside")]);
        let central = inner.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        let eocd = inner.windows(4).position(|w| w == b"PK\x05\x06").unwrap();
        // Legal prefix-adjusted inner offsets can make naive archive-offset
        // arithmetic claim that this inner directory belongs to the outer ZIP.
        let prefix = 30 + "inner.zip".len();
        inner[central + 42..central + 46].copy_from_slice(&(prefix as u32).to_le_bytes());
        inner[eocd + 16..eocd + 20].copy_from_slice(&((central + prefix) as u32).to_le_bytes());
        let outer = archive(&[("inner.zip", &inner), ("sibling.txt", b"sibling")]);
        assert_eq!(checked_size(&outer), Some(outer.len()));
    }

    #[test]
    fn stored_inner_zip_is_not_the_outer_end_and_concatenated_zip_is_separate() {
        let inner = archive(&[("inner.txt", b"inner")]);
        let outer = archive(&[("inner.zip", &inner), ("sibling.txt", b"sibling")]);
        let mut joined = outer.clone();
        joined.extend_from_slice(&inner);
        assert_eq!(checked_size(&joined), Some(outer.len()));
        assert_eq!(checked_size(&joined[outer.len()..]), Some(inner.len()));
        let scanner = crate::EmbeddedScanner::new(crate::ScannerConfig {
            mode: crate::ScanMode::Deep,
            max_scan_bytes: None,
            ..Default::default()
        });
        let findings = scanner.scan_bytes(&joined);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].size, Some(outer.len() as u64));
        assert_eq!(findings[1].offset, outer.len() as u64);
    }

    // Two streamed records use different descriptor widths. All legacy EOCD
    // values still fit, so the locator alone announces the ZIP64 end records.
    fn streamed_zip64() -> Vec<u8> {
        let source = archive(&[("a", b"first"), ("b", b"second")]);
        let eocd = source.len() - 22;
        let mut cursor = u32_at(&source, eocd + 16).unwrap() as usize;
        let mut data = Vec::new();
        let mut directory = Vec::new();
        for wide in [true, false] {
            let width = 46
                + u16_at(&source, cursor + 28).unwrap() as usize
                + u16_at(&source, cursor + 30).unwrap() as usize
                + u16_at(&source, cursor + 32).unwrap() as usize;
            let mut entry = source[cursor..cursor + width].to_vec();
            let start = u32_at(&entry, 42).unwrap() as usize;
            let packed = u32_at(&entry, 20).unwrap() as usize;
            let end = start + local_header_size(&source[start..]).unwrap() + packed;
            let mut local = source[start..end].to_vec();
            entry[8] |= 8;
            local[6] |= 8;
            local[14..26].fill(0);
            entry[42..46].copy_from_slice(&(data.len() as u32).to_le_bytes());
            data.extend(local);
            data.extend(b"PK\x07\x08");
            data.extend(&entry[16..20]);
            for field in [20, 24] {
                data.extend(&entry[field..field + 4]);
                if wide {
                    data.extend([0; 4]);
                }
            }
            directory.extend(entry);
            cursor += width;
        }
        let start = data.len() as u64;
        let size = directory.len() as u64;
        data.extend(directory);
        let record = data.len() as u64;
        data.extend(b"PK\x06\x06");
        data.extend(44u64.to_le_bytes());
        data.extend([45, 0, 45, 0]);
        data.extend([0; 8]);
        for value in [2, 2, size, start] {
            data.extend(value.to_le_bytes());
        }
        data.extend(b"PK\x06\x07");
        data.extend([0; 4]);
        data.extend(record.to_le_bytes());
        data.extend(1u32.to_le_bytes());
        data.extend(&source[eocd..eocd + 16]);
        data.extend((start as u32).to_le_bytes());
        data.extend([0; 2]);
        data
    }

    #[test]
    fn zip64_without_sentinels_is_one_extent_even_next_to_another_archive() {
        let zip = streamed_zip64();
        let mut bytes = vec![0; 99];
        bytes.extend(&zip);
        {
            let mut cursor = Cursor::new(bytes.as_slice());
            let mut input =
                crate::file_scan::Input::new(&mut cursor, bytes.len() as u64, &|| false);
            assert_eq!(checked_file_size(&mut input, 99), Some(zip.len() as u64));
            assert!(
                !input.zip_eocds_indexed(),
                "terminal extent needs metadata only"
            );
        }
        let second = bytes.len();
        bytes.extend(&zip);
        let scanner = crate::EmbeddedScanner::default();
        let hits = scanner.scan_bytes(&bytes);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].size, Some(zip.len() as u64));
        assert_eq!(hits[1].offset, second as u64);
        assert_eq!(hits[1].size, Some(zip.len() as u64));
        // Unreadable directory: don't launch an extraction per local header.
        // The second archive must still be recognized independently.
        bytes[second - 22 - 20 - 56] = 0;
        let hits = scanner.scan_bytes(&bytes);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].size, None);
        assert_eq!(hits[1].offset, second as u64);
        assert_eq!(hits[1].size, Some(zip.len() as u64));
    }

    #[test]
    fn terminal_zip_extent_does_not_scan_its_stored_payload() {
        struct Counting<'a> {
            inner: Cursor<&'a [u8]>,
            bytes: usize,
        }
        impl Read for Counting<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(bytes)?;
                self.bytes += n;
                Ok(n)
            }
        }
        impl Seek for Counting<'_> {
            fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
                self.inner.seek(seek)
            }
        }
        let inner = archive(&[("inner.txt", b"inside")]);
        let mut data = vec![0; 41];
        data.extend(archive(&[
            ("inner.zip", &inner),
            ("large", &vec![0u8; 4 * 1024 * 1024]),
        ]));
        let mut reader = Counting {
            inner: Cursor::new(data.as_slice()),
            bytes: 0,
        };
        let scanner = crate::EmbeddedScanner::new(crate::ScannerConfig {
            include_formats: vec![smartzip_core::ArchiveFormat::Zip],
            ..Default::default()
        });
        let findings = scanner
            .scan_reader(&mut reader, data.len() as u64, &|| false, 1024)
            .unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].offset, 41);
        assert_eq!(findings[0].size, Some(data.len() as u64 - 41));
        assert!(reader.bytes < 4096, "read {} bytes", reader.bytes);
    }
}
