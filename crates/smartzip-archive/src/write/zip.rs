//! 7-Zip exposes ZIP archive comments for reading but not editing. Patch only
//! the bounded EOCD of our newly created stage before independent verification.
use super::*;
use std::io::{Read, Seek, SeekFrom, Write};

fn end(file: &mut (impl Read + Seek)) -> io::Result<(u64, Vec<u8>)> {
    let size = file.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(22 + 65535);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let mut candidates = tail.windows(22).enumerate().filter(|(i, w)| {
        w.starts_with(b"PK\x05\x06")
            && *i + 22 + usize::from(u16::from_le_bytes([w[20], w[21]])) == tail.len()
    });
    let Some((i, _)) = candidates.next() else {
        return Err(invalid("missing ZIP end record"));
    };
    if candidates.next().is_some() {
        return Err(invalid("ambiguous ZIP end record"));
    }
    Ok((start + i as u64, tail[i + 22..].to_vec()))
}

pub(super) fn read(mut reader: impl Read + Seek) -> io::Result<Vec<u8>> {
    end(&mut reader).map(|v| v.1)
}
pub(super) fn set(path: &Path, value: &[u8]) -> io::Result<()> {
    let n = u16::try_from(value.len()).map_err(|_| invalid("ZIP comment is too long"))?;
    let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let (offset, _) = end(&mut file)?;
    file.seek(SeekFrom::Start(offset + 20))?;
    file.write_all(&n.to_le_bytes())?;
    file.write_all(value)?;
    file.set_len(offset + 22 + value.len() as u64)
}
