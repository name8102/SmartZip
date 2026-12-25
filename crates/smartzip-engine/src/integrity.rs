//! Checksums and archive verification are separate from recovery: previews,
//! filenames and interrupted streams are not evidence of a valid output.
mod checksums;
pub use checksums::*;

use serde::{Deserialize, Serialize};
use smartzip_archive::{
    session::{ArchiveSession, MemberProblem, OpenOptions, DEFAULT_BYTE_LIMIT},
    volumes::VolumeSet,
    EntryKind,
};
use smartzip_core::{Result, SmartZipError as Error};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct CheckOptions {
    /// Only open catalogs and check volume continuity. Never asserts data integrity.
    pub quick: bool,
    /// Native file indices in the outer archive, empty means all files.
    pub members: Vec<u32>,
    /// Explicit subsequent volumes in physical order. Empty discovers siblings.
    pub volumes: Vec<PathBuf>,
    pub recursive: bool,
    pub max_depth: usize,
    pub byte_limit: u64,
    /// Explicit credential for the outer archive only.
    pub password: Option<String>,
}
impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            quick: false,
            members: vec![],
            volumes: vec![],
            recursive: false,
            max_depth: 8,
            byte_limit: DEFAULT_BYTE_LIMIT,
            password: None,
        }
    }
}

#[derive(Clone)]
pub struct RecoveryOptions {
    pub members: Vec<u32>,
    /// Explicit subsequent volumes in physical order. Empty discovers siblings.
    pub volumes: Vec<PathBuf>,
    pub keep_incomplete: bool,
    pub retry: bool,
    pub byte_limit: u64,
    pub password: Option<String>,
}
impl Default for RecoveryOptions {
    fn default() -> Self {
        Self {
            members: vec![],
            volumes: vec![],
            keep_incomplete: false,
            retry: false,
            byte_limit: DEFAULT_BYTE_LIMIT,
            password: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Headers,
    Verified,
    Reused,
    Corrupt,
    Suspect,
    Missing,
    Unreadable,
    Unchecked,
    Unsupported,
    PasswordRequired,
    InvalidMember,
    Limit,
}
impl Status {
    pub fn complete(self) -> bool {
        matches!(self, Self::Verified | Self::Reused)
    }
    fn from_error(error: &Error) -> Self {
        match error {
            Error::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => Self::Missing,
            Error::Io { .. } => Self::Unreadable,
            Error::PasswordRequired { .. }
            | Error::PasswordIndeterminate { .. }
            | Error::WrongPassword { .. }
            | Error::PasswordAttemptsExhausted { .. } => Self::PasswordRequired,
            Error::UnsupportedFormat { .. }
            | Error::UnsupportedContainer { .. }
            | Error::UnsupportedCodec { .. } => Self::Unsupported,
            Error::CorruptedArchive { .. } => Self::Suspect,
            Error::ResourceLimit { .. } => Self::Limit,
            Error::UnsafeArchivePath { .. } => Self::InvalidMember,
            _ => Self::Unchecked,
        }
    }
}
impl From<MemberProblem> for Status {
    fn from(value: MemberProblem) -> Self {
        match value {
            MemberProblem::Corrupt => Self::Corrupt,
            MemberProblem::PasswordRequired => Self::PasswordRequired,
            MemberProblem::Unsupported => Self::Unsupported,
            MemberProblem::Io => Self::Unreadable,
            MemberProblem::InvalidMember => Self::InvalidMember,
            MemberProblem::Unchecked => Self::Unchecked,
        }
    }
}
use smartzip_archive::safety::private_directory;

fn at(path: &Path, error: io::Error) -> Error {
    Error::io(Some(path.to_owned()), error)
}
fn invalid(message: &str) -> Error {
    Error::io(None, io::Error::new(io::ErrorKind::InvalidInput, message))
}
fn cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(())
}
fn selection(session: &ArchiveSession, requested: &[u32]) -> Result<Vec<u32>> {
    if requested.is_empty() {
        return Ok(session
            .listing()
            .entries
            .iter()
            .filter_map(|e| e.native.as_ref())
            .filter(|n| n.kind == EntryKind::File)
            .map(|n| n.reference.index)
            .collect());
    }
    let mut seen = HashSet::new();
    for &index in requested {
        session.file(index)?;
        if !seen.insert(index) {
            return Err(invalid("duplicate member index"));
        }
    }
    Ok(requested.to_vec())
}
struct Source {
    set: VolumeSet,
    options: OpenOptions,
}
impl Source {
    fn collect(path: &Path, volumes: &[PathBuf]) -> io::Result<Self> {
        if !volumes.is_empty() {
            let group = crate::volumes::ExplicitVolumes::ordered(
                std::iter::once(path.to_owned())
                    .chain(volumes.iter().cloned())
                    .collect(),
            )?;
            let set = group.volume_set()?;
            let mut options = OpenOptions::new(group.input());
            options.format = Some(group.format().clone());
            return Ok(Self { set, options });
        }
        let set = VolumeSet::collect(path)?;
        let options = OpenOptions::new(smartzip_core::ArchiveInput {
            path: set.entrypoint.clone(),
            offset: 0,
            length: None,
            volumes: set
                .members
                .iter()
                .filter_map(|m| Some((m.path.file_name()?.to_str()?.to_owned(), m.path.clone())))
                .collect(),
        });
        Ok(Self { set, options })
    }
    async fn open(
        &self,
        password: Option<String>,
        byte_limit: u64,
        cancel: &CancellationToken,
    ) -> Result<ArchiveSession> {
        let mut options = self.options.clone();
        options.byte_limit = byte_limit;
        options.password = password;
        ArchiveSession::open(options, cancel.clone()).await
    }
}

mod check;
pub use check::*;

mod recovery;
pub use recovery::*;
