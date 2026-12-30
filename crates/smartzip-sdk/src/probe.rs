//! Cheap evidence is not a decoder. A hit away from offset zero is only
//! permission to try the supervised detector, never a publishable result.
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Detection {
    #[default]
    Auto,
    Deep,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// A normal container header, regardless of the filename.
    Direct,
    /// Requires the full detector; not proof of a valid archive.
    Inspect,
    /// No hint in the allowed ranges. This is not a negative deep scan.
    NoHint,
}

pub const AUTO_MIN_BYTES: u64 = 10 * 1024 * 1024;
const HEAD: usize = 65536;
const TAIL: usize = 65535 + 22; // classic end record and longest comment

pub fn archive_name(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "zip"
            | "zipx"
            | "7z"
            | "rar"
            | "tar"
            | "gz"
            | "tgz"
            | "xz"
            | "txz"
            | "zst"
            | "tzst"
            | "bz2"
            | "tbz"
            | "tbz2"
            | "lzma"
            | "lzh"
            | "lha"
            | "cab"
            | "iso"
            | "ace"
            | "arj"
            | "lz"
            | "lz4"
            | "taz"
            | "tarz"
            | "br"
    ) || ((3..=4).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_digit()))
        || (ext.len() >= 3
            && matches!(ext.as_bytes()[0], b'r' | b'z')
            && ext[1..].bytes().all(|b| b.is_ascii_digit()))
}

fn magic(bytes: &[u8]) -> bool {
    [
        b"PK\x03\x04".as_slice(),
        b"PK\x05\x06",
        b"PK\x07\x08",
        b"7z\xbc\xaf\x27\x1c",
        b"Rar!\x1a\x07",
        b"\xfd7zXZ\0",
        b"\x28\xb5\x2f\xfd",
        b"MSCF",
    ]
    .iter()
    .any(|m| bytes.starts_with(m))
}
fn hint(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .any(|(at, &b)| matches!(b, b'P' | b'7' | b'R' | 0xfd | 0x28 | b'M') && magic(&bytes[at..]))
}

// Skip payloads by declared chunk length. Never walk an unbounded number
// of chunks or trust a media length as an archive offset without validation.
fn boundary<R: Read + Seek>(r: &mut R, head: &[u8], size: u64) -> io::Result<bool> {
    let png = head.starts_with(b"\x89PNG\r\n\x1a\n");
    let riff = head.starts_with(b"RIFF");
    if !png && !riff && head.get(4..8) != Some(b"ftyp") {
        return Ok(false);
    }
    let mut pos = if png { 8 } else { 0 };
    for _ in 0..32 {
        if size - pos < 16 {
            break;
        }
        let mut block = [0; 16];
        let data = if pos + 16 <= head.len() as u64 {
            &head[pos as usize..][..16]
        } else {
            r.seek(SeekFrom::Start(pos))?;
            r.read_exact(&mut block)?;
            &block[..]
        };
        if magic(data) {
            return Ok(true);
        }
        let raw = data[..4].try_into().unwrap();
        let len = if png {
            u64::from(u32::from_be_bytes(raw)) + 12
        } else if riff {
            if pos != 0 {
                break;
            }
            u64::from(u32::from_le_bytes(data[4..8].try_into().unwrap())) + 8
        } else {
            match u32::from_be_bytes(raw) {
                1 => u64::from_be_bytes(data[8..16].try_into().unwrap()),
                n => u64::from(n),
            }
        };
        if len < 8 || len > size - pos {
            break;
        }
        pos += len;
    }
    Ok(false)
}

/// Reads at most a normal header below the auto threshold or on Skip.
/// Auto uses two fixed windows and up to 32 short media boundary reads.
pub fn probe<R: Read + Seek>(r: &mut R, size: u64, policy: Detection) -> io::Result<Probe> {
    r.seek(SeekFrom::Start(0))?;
    let mut prefix = [0; 512];
    let n = size.min(512) as usize;
    r.read_exact(&mut prefix[..n])?;
    let p = &prefix[..n];
    if magic(p)
        || p.starts_with(b"\x1f\x8b\x08")
        || p.starts_with(b"BZh")
        || p.get(257..262) == Some(b"ustar")
    {
        return Ok(Probe::Direct);
    }
    if policy == Detection::Deep {
        return Ok(Probe::Inspect);
    }
    if policy == Detection::Skip || size < AUTO_MIN_BYTES {
        return Ok(Probe::NoHint);
    }
    let mut head = vec![0; HEAD];
    head[..n].copy_from_slice(p);
    r.read_exact(&mut head[n..])?;
    if hint(&head) || boundary(r, &head, size)? {
        return Ok(Probe::Inspect);
    }
    r.seek(SeekFrom::Start(size - TAIL as u64))?;
    let mut tail = vec![0; TAIL];
    r.read_exact(&mut tail)?;
    Ok(
        if hint(&tail)
            || tail.ends_with(b"\xc4\x3d\x7b\x00\x40\x07\x00")
            || tail.ends_with(b"\x03\x05\x04\x00")
        {
            Probe::Inspect
        } else {
            Probe::NoHint
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    struct Count(Cursor<Vec<u8>>, usize);
    impl Read for Count {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(b)?;
            self.1 += n;
            Ok(n)
        }
    }
    impl Seek for Count {
        fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
            self.0.seek(p)
        }
    }
    #[test]
    fn bounded_and_policy_scoped() {
        let mut f = Count(Cursor::new(vec![0; AUTO_MIN_BYTES as usize]), 0);
        let size = AUTO_MIN_BYTES;
        assert_eq!(probe(&mut f, size, Detection::Auto).unwrap(), Probe::NoHint);
        assert_eq!(f.1, HEAD + TAIL);
        f.0.get_mut()[size as usize - 22..][..4].copy_from_slice(b"PK\x05\x06");
        assert_eq!(
            probe(&mut f, size, Detection::Auto).unwrap(),
            Probe::Inspect
        );
        f.1 = 0;
        assert_eq!(
            probe(&mut f, size - 1, Detection::Auto).unwrap(),
            Probe::NoHint
        );
        assert_eq!(probe(&mut f, size, Detection::Skip).unwrap(), Probe::NoHint);
        assert_eq!(f.1, 1024);
        assert_eq!(probe(&mut f, 500, Detection::Deep).unwrap(), Probe::Inspect);
        f.0.get_mut()[..4].copy_from_slice(b"PK\x03\x04");
        assert_eq!(probe(&mut f, 500, Detection::Skip).unwrap(), Probe::Direct);
    }
    #[test]
    fn large_video_with_interior_7z_header() {
        let mut f = Count(Cursor::new(vec![0; AUTO_MIN_BYTES as usize]), 0);
        let b = f.0.get_mut();
        b[..8].copy_from_slice(b"\x00\x00\x00\x10ftyp");
        b[16..24].copy_from_slice(b"\x00\x10\x00\x00mdat");
        b[(1 << 20) + 16..][..6].copy_from_slice(b"7z\xbc\xaf\x27\x1c");
        assert_eq!(
            probe(&mut f, AUTO_MIN_BYTES, Detection::Auto).unwrap(),
            Probe::Inspect
        );
        assert_eq!(f.1, HEAD + 16);
    }
}
