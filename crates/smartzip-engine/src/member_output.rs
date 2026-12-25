//! Name planning and publication of verified members on the target filesystem.
pub(crate) use smartzip_archive::paths::{inspect, Names, NoReplace};
use smartzip_archive::{ArchiveEntry, EntryKind};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) struct PlannedMember {
    pub entry: ArchiveEntry,
    pub target: PathBuf,
}

pub(crate) fn usable(entry: &ArchiveEntry) -> Option<PathBuf> {
    if entry
        .native
        .as_ref()
        .is_some_and(|n| n.kind == EntryKind::Special)
    {
        return None;
    }
    smartzip_archive::safety::safe_entry_path(entry.path.to_string_lossy().as_bytes())
}

/// Consume attributes while iterating: NFS clients can request READDIRPLUS
/// for subsequent directory pages. Cap speculative work by this catalog's
/// demand, not the total size of an unrelated destination directory.
#[derive(Default)]
pub(crate) struct DirectoryInventory {
    empty: HashSet<PathBuf>,
}
impl DirectoryInventory {
    pub fn prefetch(&mut self, directory: &Path, demand: usize) {
        let mut entries = match fs::read_dir(directory) {
            Ok(iter) => iter,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.empty.insert(directory.into());
                return;
            }
            Err(_) => return, // A searchable directory need not be listable.
        };
        let Some(first) = entries.next() else {
            self.empty.insert(directory.into());
            return;
        };
        for entry in std::iter::once(first).chain(entries).take(demand).flatten() {
            // Warm the kernel's attribute cache. In particular do not hold
            // stale size/type evidence across an interactive collision prompt.
            let _ = entry.metadata();
        }
    }

    pub fn inspect(&self, path: &Path) -> io::Result<Option<fs::Metadata>> {
        if path.parent().is_some_and(|p| self.empty.contains(p)) {
            Ok(None)
        } else {
            // Case folding, an incomplete listing or a concurrent creator:
            // never infer absence from a nonempty directory's spelling.
            inspect(path)
        }
    }
}

pub(crate) fn already_present(
    path: &Path,
    metadata: &fs::Metadata,
    entry: &ArchiveEntry,
    crc: bool,
) -> io::Result<bool> {
    if !metadata.is_file() || entry.uncompressed_size != Some(metadata.len()) {
        return Ok(false);
    }
    if !crc {
        return Ok(true);
    }
    let Some(expected) = entry.native.as_ref().and_then(|n| n.crc) else {
        return Ok(false);
    };
    let mut hasher = crc32fast::Hasher::new();
    let mut file = fs::File::open(path)?;
    let mut buffer = [0u8; 64 * 1024];
    use std::io::Read;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize() == expected)
}
