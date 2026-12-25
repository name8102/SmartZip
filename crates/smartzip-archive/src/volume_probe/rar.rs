use super::{VolumeProbeResult, VolumeStructure};
use smartzip_core::ArchiveFormat;

const RAR4_MAGIC: &[u8] = b"Rar!\x1a\x07\x00";
const RAR5_MAGIC: &[u8] = b"Rar!\x1a\x07\x01\x00";

/// Probe RAR volume structure.
/// - Uses flags in main header where cheaply readable.
/// - Covers RAR5 and RAR3/4 sufficiently for resolver needs.
pub(super) fn probe_rar(header: &[u8]) -> Option<VolumeProbeResult> {
    if header.len() < 8 {
        return None;
    }
    if header.starts_with(RAR5_MAGIC) {
        return Some(probe_rar5(header));
    }
    if header.starts_with(RAR4_MAGIC) {
        return Some(probe_rar4(header));
    }
    None
}

fn probe_rar5(header: &[u8]) -> VolumeProbeResult {
    // RAR5 after 8-byte signature: sequence of headers each starting with CRC32.
    // Main header (type 1) general flags 0x0001 = extra area present, 0x0002 = data area present.
    // Archive flags (volume 0x0001, volume number present 0x0002) are inside data area, not header flags.
    // Correct parsing must skip extra area and read archive flags from data.
    if header.len() <= 8 {
        return VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Rar,
            logical_volume_index: None,
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        });
    }
    match parse_rar5_main_flags(&header[8..]) {
        Some((is_volume, volume_number)) => {
            if is_volume {
                // Volume flag alone does not imply not-last; last volume also has it. End-of-archive header determines last.
                VolumeProbeResult::MultiVolume(VolumeStructure {
                    format: ArchiveFormat::Rar,
                    logical_volume_index: volume_number,
                    expected_volume_count: None,
                    expected_logical_size: None,
                    is_last_volume: None,
                })
            } else {
                VolumeProbeResult::Standalone(ArchiveFormat::Rar)
            }
        }
        None => VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Rar,
            logical_volume_index: None,
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        }),
    }
}

fn parse_rar5_main_flags(data: &[u8]) -> Option<(bool, Option<u32>)> {
    let mut pos = 0usize;
    let _crc = read_bytes(data, &mut pos, 4)?;
    let _header_size = read_vint(data, &mut pos)?;
    let header_type = read_vint(data, &mut pos)?;
    if header_type != 1 {
        return None;
    }
    let hdr_flags = read_vint(data, &mut pos)?;
    let has_extra = (hdr_flags & 0x01) != 0;
    let extra_size = if has_extra {
        read_vint(data, &mut pos)?
    } else {
        0
    };
    if data.len() < pos + 1 {
        return None;
    }
    let arc_flags = read_vint(data, &mut pos)?;
    let is_volume = (arc_flags & 0x01) != 0;
    let has_vol_number = (arc_flags & 0x02) != 0;
    let vol_number = if has_vol_number {
        Some(u32::try_from(read_vint(data, &mut pos)?).ok()?)
    } else if is_volume {
        // First volume has no explicit number field; it is logical 0
        Some(0)
    } else {
        None
    };
    if has_extra && data.len() < pos.checked_add(usize::try_from(extra_size).ok()?)? {
        return None;
    }
    Some((is_volume, vol_number))
}

fn read_bytes<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Option<&'a [u8]> {
    if *pos + n > data.len() {
        return None;
    }
    let v = &data[*pos..*pos + n];
    *pos += n;
    Some(v)
}

fn read_vint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0;
    loop {
        if *pos >= data.len() {
            return None;
        }
        let b = data[*pos];
        *pos += 1;
        if shift == 63 && b > 1 {
            return None;
        }
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            break;
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    Some(result)
}

fn probe_rar4(header: &[u8]) -> VolumeProbeResult {
    // header is already truncated to actually read bytes (&header[..n])
    if header.len() < 13 {
        return VolumeProbeResult::PossiblyMultiVolume(VolumeStructure {
            format: ArchiveFormat::Rar,
            logical_volume_index: None,
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        });
    }
    let flags = u16::from_le_bytes([header[10], header[11]]);
    let is_volume = (flags & 0x0001) != 0;
    if is_volume {
        // Try to read volume number? In old RAR, volume number stored in main header reserve?
        // For old-style .r00 volumes, numbering is implicit via extension.
        // We'll treat logical index as None and let filename sequence drive it.
        // Check if last volume: old RAR last volume may have flag 0x0002? Not exactly.
        // Use is_last_volume = None for now.
        VolumeProbeResult::MultiVolume(VolumeStructure {
            format: ArchiveFormat::Rar,
            logical_volume_index: None,
            expected_volume_count: None,
            expected_logical_size: None,
            is_last_volume: None,
        })
    } else {
        // Check if file is old-style volume like .r00? Need to see if file extension is numeric?
        // If file ends with .rar and no volume flag, it's standalone.
        // But we still need to handle old-style volumes where main header still has volume flag?
        // Assume standalone if no volume flag.
        // Additionally, if file size is small and we cannot see end header, keep as standalone.
        // To be safe, treat as standalone; resolver will fallback to filename hypotheses if needed.
        VolumeProbeResult::Standalone(ArchiveFormat::Rar)
    }
}
