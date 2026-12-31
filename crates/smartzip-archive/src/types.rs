use serde::{Deserialize, Serialize};
use smartzip_core::{ArchiveFormat, EncodingMode};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveProbe {
    pub path: PathBuf,
    pub format: Option<ArchiveFormat>,
    pub encrypted: Option<bool>,
    pub supported: bool,
}

#[derive(Debug, Clone)]
pub struct ListRequest {
    /// Optional, local-only ZIP directory prepared before prompting.
    pub names: Option<Arc<crate::zip_names::NameCatalog>>,
    pub archive: PathBuf,
    pub format: Option<ArchiveFormat>,
    pub password: Option<String>,
    pub encoding: EncodingMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntry {
    #[serde(default)]
    pub native: Option<NativeEntry>,
    pub path: PathBuf,
    #[serde(default)]
    pub compressed_size: Option<u64>,
    #[serde(default)]
    pub uncompressed_size: Option<u64>,
    pub is_dir: bool,
}

/// Original member records are immutable. A corrected directory shares them
/// with its parent and substitutes only records with a different visible path.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(from = "Vec<ArchiveEntry>")]
pub struct ArchiveEntries {
    original: Arc<Vec<ArchiveEntry>>,
    edits: BTreeMap<usize, Arc<ArchiveEntry>>,
}

impl From<Vec<ArchiveEntry>> for ArchiveEntries {
    fn from(entries: Vec<ArchiveEntry>) -> Self {
        Self {
            original: Arc::new(entries),
            edits: BTreeMap::new(),
        }
    }
}

impl Serialize for ArchiveEntries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl PartialEq for ArchiveEntries {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}
impl Eq for ArchiveEntries {}

impl std::ops::Index<usize> for ArchiveEntries {
    type Output = ArchiveEntry;
    fn index(&self, index: usize) -> &ArchiveEntry {
        self.edits
            .get(&index)
            .map_or_else(|| &self.original[index], Arc::as_ref)
    }
}

impl ArchiveEntries {
    pub fn len(&self) -> usize {
        self.original.len()
    }
    pub fn is_empty(&self) -> bool {
        self.original.is_empty()
    }
    pub fn first(&self) -> Option<&ArchiveEntry> {
        self.get(0)
    }
    pub fn get(&self, index: usize) -> Option<&ArchiveEntry> {
        (index < self.len()).then(|| &self[index])
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &ArchiveEntry> {
        let mut edits = self.edits.iter().peekable();
        self.original.iter().enumerate().map(move |(index, entry)| {
            while edits.peek().is_some_and(|(&i, _)| i < index) {
                edits.next();
            }
            edits
                .next_if(|(&i, _)| i == index)
                .map_or(entry, |(_, edit)| edit.as_ref())
        })
    }

    pub fn native(&self, index: u32) -> Option<&NativeEntry> {
        // Bound sessions validate dense native indices. Public listings may
        // instead be filtered, reordered or interleaved with other records.
        self.original
            .get(index as usize)
            .and_then(|entry| entry.native.as_ref())
            .filter(|n| n.reference.index == index)
            .or_else(|| {
                self.original
                    .iter()
                    .filter_map(|entry| entry.native.as_ref())
                    .find(|n| n.reference.index == index)
            })
    }

    pub(crate) fn rename(&mut self, index: usize, path: PathBuf) {
        let entry = &self.original[index];
        if entry.path == path {
            self.edits.remove(&index);
        } else {
            let mut updated = entry.clone();
            updated.path = path;
            self.edits.insert(index, Arc::new(updated));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveListing {
    #[serde(default)]
    pub physical: smartzip_sevenzip::PhysicalArchive,
    pub format: Option<ArchiveFormat>,
    #[serde(default)]
    pub header_password_verified: bool,
    pub entries: ArchiveEntries,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRequest {
    pub archive: PathBuf,
    pub format: Option<ArchiveFormat>,
    pub password: Option<String>,
    pub encoding: EncodingMode,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResult {
    pub ok: bool,
    pub encrypted: Option<bool>,
    #[serde(default)]
    pub diagnostics: crate::integrity::BackendTestDiagnostics,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractArchiveRequest {
    #[serde(default)]
    pub selection: Option<Vec<EntryRef>>,
    pub archive: PathBuf,
    pub format: Option<ArchiveFormat>,
    pub output_dir: PathBuf,
    pub password: Option<String>,
    pub encoding: EncodingMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractArchiveResult {
    #[serde(default)]
    pub manifest: Option<OutputManifest>,
    pub output_dir: PathBuf,
    /// Encryption evidence from the extraction's existing metadata/preflight.
    #[serde(default)]
    pub encrypted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<MemberAttempt>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberAttempt {
    /// Verified regular members, each stored in staging under its decimal index.
    pub verified: Vec<u32>,
    /// Native result codes for unsuccessful members; missing indices were not completed.
    pub failures: std::collections::BTreeMap<u32, i32>,
    pub error: Option<BackendFailure>,
    pub retry_password: bool,
    /// None means that this attempt did not inspect the byte stream.
    pub signature_hits: Option<std::collections::BTreeSet<u32>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendFailure {
    pub category: String,
    pub detail: String,
    pub hresult: i32,
    pub stream_errors: Vec<smartzip_sevenzip::StreamError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCommandOutput {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Member identity survives name/encoding changes and is checked on reopen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryRef {
    pub catalog_id: String,
    pub index: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Directory,
    SymbolicLink,
    HardLink,
    Special,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeEntry {
    pub reference: EntryRef,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
    pub encrypted: Option<bool>,
    pub method: Option<String>,
    pub crc: Option<u32>,
    pub block: Option<u64>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputManifest {
    pub files: Vec<OutputFile>,
    pub entries: u64,
    pub bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFile {
    pub relative_path: PathBuf,
    pub size: u64,
}
