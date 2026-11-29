use super::{VolumeProbeResult, VolumeStructure};
use smartzip_core::ArchiveFormat;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const ZIP64_EOCD_LOC_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];

const LOCAL_HEADER: &[u8] = b"PK\x03\x04";

pub(super) fn probe_zip(file: &mut File, file_len: u64, head: &[u8]) -> Option<VolumeProbeResult> {
    if file_len < 22 {
        return None;
    }
    // The common no-comment ZIP puts the EOCD in the last 22 bytes. Leave
    // room for ZIP64's locator without reading payload bytes on this path.
    if head.starts_with(LOCAL_HEADER) && file_len >= 42 {
        let mut tail = [0; 42];
        file.seek(SeekFrom::Start(file_len - 42)).ok()?;
        file.read_exact(&mut tail).ok()?;
        if find_eocd(&tail) == Some(20) {
            return classify_eocd(&tail, 20, file_len - 42);
        }
    }
    // Search for EOCD near end, up to 64KB + EOCD size as per spec.
    let search_len = std::cmp::min(file_len, 65557 + 22) as usize;
    let start = file_len - search_len as u64;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; search_len];
    file.read_exact(&mut buf).ok()?;

    if let Some(eocd_pos) = find_eocd(&buf) {
        classify_eocd(&buf, eocd_pos, start)
    } else if head.starts_with(LOCAL_HEADER) {
        // Local header alone cannot distinguish truncation from a split ZIP.
        Some(VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Zip,
            logical_volume_index: None,
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        }))
    } else {
        None
    }
}

fn classify_eocd(buf: &[u8], eocd_pos: usize, start: u64) -> Option<VolumeProbeResult> {
    let eocd = &buf[eocd_pos..];
    if eocd.len() < 22 {
        return None;
    }
    // EOCD fields: offset 4 = this disk, 6 = central dir start disk, 8 = entries this disk, 10 = total entries, 12 = central dir size, 16 = central dir offset, 20 = comment len
    let this_disk = u16::from_le_bytes([eocd[4], eocd[5]]) as u32;
    let cd_start_disk = u16::from_le_bytes([eocd[6], eocd[7]]) as u32;
    let entries_this_disk = u16::from_le_bytes([eocd[8], eocd[9]]) as u32;
    let total_entries = u16::from_le_bytes([eocd[10], eocd[11]]) as u32;
    let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as u64;
    let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as u64;
    let is_zip64_placeholder = total_entries == 0xFFFF
        || entries_this_disk == 0xFFFF
        || cd_size == 0xFFFFFFFF
        || cd_offset == 0xFFFFFFFF;
    if is_zip64_placeholder {
        if let Some(z64) = probe_zip64(buf, eocd_pos) {
            return Some(z64);
        }
        // ZIP64 placeholder but locator not found or invalid -> not definite MultiVolume, downgrade to Possibly
        return Some(VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Zip,
            logical_volume_index: Some(this_disk),
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        }));
    }
    // Strong standalone closure check: check if central directory is within this file and disk numbers are zero.
    let cd_end = cd_offset.saturating_add(cd_size);
    // EOCD position relative to start of file = start + eocd_pos
    let eocd_file_offset = start + eocd_pos as u64;
    // If this is single disk, this_disk==0, cd_start_disk==0, and CD fits before EOCD with correct adjacency (allowing comment)
    let is_single_disk = this_disk == 0 && cd_start_disk == 0;
    let standalone =
        is_single_disk && cd_end <= eocd_file_offset && (eocd_file_offset - cd_end) < 65536;
    // Also total entries consistency
    if standalone {
        // Additionally, if file has ZIP64 locator, not standalone.
        return Some(VolumeProbeResult::Standalone(ArchiveFormat::Zip));
    } else if this_disk != 0 || cd_start_disk != 0 {
        // For spanned ZIP, EOCD's this_disk is 0-based last disk number, so expected count = this_disk+1.
        let is_last = Some(true);
        return Some(VolumeProbeResult::MultiVolume(VolumeStructure {
            format: ArchiveFormat::Zip,
            logical_volume_index: Some(this_disk),
            expected_volume_count: Some(this_disk + 1),
            expected_logical_size: None,
            is_last_volume: is_last,
        }));
    } else {
        // EOCD found but not single disk? Could be spanned but EOCD corrupted.
        // Treat as PossiblyMultiVolume if disk numbers indicate split but closure not strong.
        return Some(VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Zip,
            logical_volume_index: Some(this_disk),
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        }));
    }
}

fn find_eocd(buf: &[u8]) -> Option<usize> {
    // Search backwards for EOCD sig.
    if buf.len() < 4 {
        return None;
    }
    for i in (0..=buf.len() - 4).rev() {
        if buf[i..i + 4] == EOCD_SIG {
            // Validate comment len matches remaining bytes
            if buf.len() >= i + 22 {
                let comment_len = u16::from_le_bytes([buf[i + 20], buf[i + 21]]) as usize;
                if i + 22 + comment_len == buf.len()
                    || i + 22 + comment_len <= buf.len()
                        && buf.len() - (i + 22 + comment_len) < 1024
                {
                    // Accept
                    return Some(i);
                }
            } else {
                return Some(i);
            }
        }
    }
    None
}

fn probe_zip64(buf: &[u8], eocd_pos: usize) -> Option<VolumeProbeResult> {
    // ZIP64 EOCD locator is 20 bytes: 0:sig, 4:disk with ZIP64 EOCD, 8:offset to ZIP64 EOCD (8 bytes), 16:total disks (4 bytes)
    if eocd_pos < 20 {
        return None;
    }
    let locator_pos = eocd_pos.saturating_sub(20);
    let mut found = None;
    for i in locator_pos..eocd_pos {
        if i + 20 <= buf.len() && buf[i..i + 4] == ZIP64_EOCD_LOC_SIG {
            found = Some(i);
            break;
        }
    }
    let locator = found?;
    if locator + 20 > buf.len() {
        return None;
    }
    let disk_with_eocd = u32::from_le_bytes([
        buf[locator + 4],
        buf[locator + 5],
        buf[locator + 6],
        buf[locator + 7],
    ]);
    let total_disks = u32::from_le_bytes([
        buf[locator + 16],
        buf[locator + 17],
        buf[locator + 18],
        buf[locator + 19],
    ]);
    // For ZIP64, the current file containing the locator/EOCD is the last disk, so its logical index is total_disks-1.
    // disk_with_eocd is where ZIP64 EOCD starts, not necessarily the current disk's index.
    let current_logical = total_disks.checked_sub(1);
    if total_disks == 1 && disk_with_eocd == 0 {
        return Some(VolumeProbeResult::Standalone(ArchiveFormat::Zip));
    } else if total_disks > 1 {
        return Some(VolumeProbeResult::MultiVolume(VolumeStructure {
            format: ArchiveFormat::Zip,
            logical_volume_index: current_logical,
            expected_volume_count: Some(total_disks),
            expected_logical_size: None,
            is_last_volume: Some(true),
        }));
    } else {
        return Some(VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Zip,
            logical_volume_index: current_logical,
            expected_volume_count: Some(total_disks),
            expected_logical_size: None,
            is_last_volume: None,
        }));
    }
}
