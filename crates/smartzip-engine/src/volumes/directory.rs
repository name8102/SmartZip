use std::collections::HashMap;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

use super::sequence::OrdinalToken;

#[derive(Debug, Clone)]
pub struct DirectoryFile {
    pub path: PathBuf,
    pub normalized_name: String,
    pub filename_ordinals: Vec<OrdinalToken>,
}

#[derive(Debug, Clone)]
pub struct DirectoryVolumeIndex {
    pub directory: PathBuf,
    pub files: Vec<DirectoryFile>,
    // Cache normalized analysis strings, original PathBuf unchanged.
}

impl DirectoryVolumeIndex {
    pub fn from_directory(dir: &Path) -> std::io::Result<Self> {
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                paths.push(entry.path());
            }
        }
        Ok(Self::from_paths(dir, paths))
    }

    pub(super) fn from_paths(dir: &Path, paths: Vec<PathBuf>) -> Self {
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let normalized = file_name.nfkc().collect::<String>();
            let ordinals = super::sequence::parse_ordinal_tokens(&normalized);
            files.push(DirectoryFile {
                path,
                normalized_name: normalized,
                filename_ordinals: ordinals,
            });
        }
        // Deterministic order for tests
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Self {
            directory: dir.to_path_buf(),
            files,
        }
    }

    pub fn find_file(&self, path: &Path) -> Option<&DirectoryFile> {
        self.files
            .binary_search_by(|file| file.path.as_path().cmp(path))
            .ok()
            .map(|index| &self.files[index])
    }
}

/// Task-scoped cache to avoid repeated read_dir for same directory.
#[derive(Debug, Default)]
pub struct DirectoryIndexCache {
    cache: HashMap<PathBuf, (Option<std::time::SystemTime>, DirectoryVolumeIndex)>,
}

impl DirectoryIndexCache {
    pub fn get_or_index(&mut self, dir: &Path) -> std::io::Result<&DirectoryVolumeIndex> {
        // Sibling lanes and recursion can publish new files into a directory
        // indexed during submission. Reuse names, not stale probe results.
        let modified = std::fs::metadata(dir)?.modified().ok();
        if modified.is_none() || self.cache.get(dir).is_none_or(|(old, _)| *old != modified) {
            self.cache.insert(
                dir.into(),
                (modified, DirectoryVolumeIndex::from_directory(dir)?),
            );
        }
        Ok(&self.cache[dir].1)
    }
}
