//! Never put external edits in an evictable preview cache. Keep the copy
//! independently discoverable even if the source has moved, changed or vanished.
use crate::preferences::Preferences;
use serde::{Deserialize, Serialize};
use smartzip_archive::{
    session::ArchiveSession,
    write::{Source, Version},
};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
struct Note {
    source: PathBuf,
    version: Version,
    index: u32,
    relative: PathBuf,
    original: Version,
}
#[derive(Clone)]
pub struct WorkingCopy {
    note: Note,
    directory: PathBuf,
}
pub fn root() -> Result<PathBuf, String> {
    Ok(Preferences::path()?.with_file_name("working-copies"))
}
impl WorkingCopy {
    pub fn path(&self) -> PathBuf {
        self.directory.join(&self.note.relative)
    }
    pub fn index(&self) -> u32 {
        self.note.index
    }
    pub fn source(&self) -> &Path {
        &self.note.source
    }
    pub fn matches(&self, source: &Source) -> bool {
        self.note.source == source.path
            && self.note.version == source.version
            && source.check().is_ok()
    }
    pub fn changed(&self) -> bool {
        self.stamp().ok().is_none_or(|v| v != self.note.original)
    }
    pub fn stamp(&self) -> io::Result<Version> {
        let path = self.path();
        let resolved = path.canonicalize()?;
        if !resolved.starts_with(self.directory.canonicalize()?) {
            return Err(io::Error::other("工作副本已被替换为外部链接"));
        }
        Ok(Source::capture(path, None)?.version)
    }
    // A verified in-place save may reorder members. Rebind by a unique
    // committed name, never by the old index or the editor's current bytes.
    pub fn committed(
        &mut self,
        new_source: &Source,
        index: u32,
        version: Version,
    ) -> io::Result<()> {
        if self.note.source != new_source.path || !self.directory.is_dir() {
            return Err(io::Error::other("工作副本来源已改变"));
        }
        let mut note = self.note.clone();
        note.version = new_source.version.clone();
        note.index = index;
        note.original = version;
        let mut tmp = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut tmp, &note)?;
        tmp.persist(self.directory.join("source.json"))
            .map_err(|e| e.error)?;
        self.note = note;
        Ok(())
    }

    pub fn discard(&self) -> io::Result<()> {
        fs::remove_dir_all(&self.directory)
    }
}
pub async fn open(
    session: &ArchiveSession,
    index: u32,
    source: &Source,
    cancel: CancellationToken,
) -> Result<WorkingCopy, String> {
    source.check().map_err(|e| e.to_string())?;
    let base = root()?;
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let temp = smartzip_archive::safety::private_directory()
        .prefix("edit-")
        .tempdir_in(&base)
        .map_err(|e| e.to_string())?;
    let path = crate::archive_browser::export(session, index, temp.path(), cancel).await?;
    let original = Source::capture(&path, None)
        .map_err(|e| e.to_string())?
        .version;
    let note = Note {
        source: source.path.clone(),
        version: source.version.clone(),
        index,
        relative: path
            .strip_prefix(temp.path())
            .map_err(|e| e.to_string())?
            .into(),
        original,
    };
    let meta = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp.path().join("source.json"))
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(&meta, &note).map_err(|e| e.to_string())?;
    meta.sync_all().map_err(|e| e.to_string())?;
    Ok(WorkingCopy {
        note,
        directory: temp.keep(),
    })
}
pub fn list() -> Result<Vec<WorkingCopy>, String> {
    let base = root()?;
    if !base.try_exists().map_err(|e| e.to_string())? {
        return Ok(vec![]);
    }
    let entries = fs::read_dir(base).map_err(|e| e.to_string())?;
    Ok(entries
        .flatten()
        .filter_map(|e| {
            if !e.file_name().to_str()?.starts_with("edit-") || !e.file_type().ok()?.is_dir() {
                return None;
            }
            let directory = e.path();
            let path = directory.join("source.json");
            let m = fs::symlink_metadata(&path).ok()?;
            if !m.is_file() || m.len() > 65536 {
                return None;
            }
            let note: Note = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
            if !note.relative.starts_with("contents")
                || !note
                    .relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return None;
            }
            let copy = WorkingCopy { note, directory };
            copy.stamp().ok()?;
            Some(copy)
        })
        .collect())
}
/// A double-click must never run an installer, shell script, shortcut,
/// workflow or application from untrusted content, even after renaming.
pub fn may_open(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "rst"
            | "rtf"
            | "csv"
            | "tsv"
            | "pdf"
            | "epub"
            | "ods"
            | "odt"
            | "odp"
            | "docx"
            | "xlsx"
            | "pptx"
            | "doc"
            | "xls"
            | "ppt"
            | "pages"
            | "numbers"
            | "key"
            | "log"
            | "xml"
            | "json"
            | "toml"
            | "yml"
            | "yaml"
            | "ini"
            | "conf"
            | "srt"
            | "ass"
            | "vtt"
            | "rs"
            | "c"
            | "cpp"
            | "h"
            | "java"
            | "go"
            | "css"
            | "nix"
            | "png"
            | "jpg"
            | "jpeg"
            | "bmp"
            | "ico"
            | "gif"
            | "heic"
            | "heif"
            | "webp"
            | "svg"
            | "avif"
            | "tiff"
            | "tif"
            | "psd"
            | "mp4"
            | "avi"
            | "m4v"
            | "webm"
            | "mkv"
            | "mov"
            | "opus"
            | "wav"
            | "mp3"
            | "ogg"
            | "m4a"
            | "flac"
            | "aac"
    )
}
