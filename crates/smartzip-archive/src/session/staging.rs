use super::*;
use crate::{
    paths::{Names, NoReplace},
    ExtractArchiveRequest,
};
use std::{collections::HashSet, fs, io, path::PathBuf};
use tempfile::TempDir;

#[derive(Debug, Clone, serde::Serialize)]
pub struct StagedMember {
    pub index: u32,
    /// Validated, collision-resolved relative path; never the source of identity.
    pub path: PathBuf,
    pub size: u64,
}

/// Reasons are scoped to the requested entry. A missing item result does
/// not prove corruption, and an encrypted data error may be a credential issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberProblem {
    InvalidMember,
    PasswordRequired,
    Unsupported,
    Corrupt,
    Io,
    Unchecked,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MemberIssue {
    pub index: u32,
    pub error: MemberProblem,
}

/// All members in this batch have passed native verification. The host may
/// stream them by index or publish the entire tree into a new directory.
#[derive(Debug)]
pub struct VerifiedBatch {
    root: TempDir,
    members: Vec<StagedMember>,
    verified: std::sync::OnceLock<HashSet<u32>>,
    failed: Vec<MemberIssue>,
    recoverable: HashSet<u32>,
    structural_error: bool,
}

fn at(path: &Path, error: io::Error) -> SmartZipError {
    SmartZipError::io(Some(path.into()), error)
}

impl VerifiedBatch {
    /// A container-level failure remains even if each recovered file
    /// independently matches its own checksum and size.
    pub fn structural_error(&self) -> bool {
        self.structural_error
    }
    fn contains(&self, index: u32) -> bool {
        self.verified
            .get_or_init(|| self.members.iter().map(|item| item.index).collect())
            .contains(&index)
    }
    pub fn members(&self) -> &[StagedMember] {
        &self.members
    }
    pub fn failed(&self) -> &[MemberIssue] {
        &self.failed
    }
    /// Publish one verified regular file to a host-validated destination.
    /// Never use an archive path directly. The destination parent must exist.
    pub fn publish_member(&self, index: u32, target: &Path, overwrite: bool) -> Result<()> {
        if !self.contains(index) {
            return Err(invalid_member(index));
        }
        let staged = self.root.path().join(index.to_string());
        if overwrite && fs::symlink_metadata(target).is_ok_and(|m| m.is_file()) {
            fs::rename(staged, target).map_err(|error| at(target, error))
        } else {
            NoReplace::default()
                .commit(&staged, target)
                .map_err(|error| at(target, error))
        }
    }

    pub fn open(&self, index: u32) -> Result<fs::File> {
        if !self.contains(index) {
            return Err(invalid_member(index));
        }
        let path = self.root.path().join(index.to_string());
        fs::File::open(&path).map_err(|e| at(&path, e))
    }

    /// Only a plaintext member with a specific data, CRC or end-of-stream
    /// failure can expose bytes for explicit quarantine. Never publish them
    /// using the member's original name or alongside confirmed output.
    /// The recovery parent must be a fresh, private directory. Move on the
    /// same filesystem, without duplicating a potentially huge failed stream.
    pub fn quarantine(&self, index: u32) -> Result<Option<PathBuf>> {
        if !self.recoverable.contains(&index) {
            return Ok(None);
        }
        let path = self.root.path().join(index.to_string());
        let metadata = match fs::symlink_metadata(&path) {
            Ok(value) => value,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(at(&path, e)),
        };
        if !metadata.is_file() || metadata.len() == 0 {
            return Ok(None);
        }
        let parent = self
            .root
            .path()
            .parent()
            .ok_or_else(|| invalid_member(index))?;
        let name = PathBuf::from(format!("incomplete/{index}.partial"));
        let output = parent.join(&name);
        let dir = parent.join("incomplete");
        fs::create_dir_all(&dir).map_err(|e| at(&dir, e))?;
        if !fs::symlink_metadata(&dir)
            .map_err(|e| at(&dir, e))?
            .is_dir()
        {
            return Err(invalid_member(index));
        }
        NoReplace::default()
            .commit(&path, &output)
            .map_err(|e| at(&output, e))?;
        Ok(Some(name))
    }

    /// Destination must be new, in the same trusted parent as the staging
    /// directory. No part of the requested tree is visible on failure.
    pub fn publish(self, output: &Path, cancel: &CancellationToken) -> Result<Vec<StagedMember>> {
        if self.members.is_empty() {
            return Ok(vec![]);
        }
        let tree = self.root.path().join("tree");
        let commit = NoReplace::default();
        fs::create_dir(&tree).map_err(|e| at(&tree, e))?;
        for member in &self.members {
            cancelled(cancel)?;
            let path = tree.join(&member.path);
            let parent = path.parent().ok_or_else(|| invalid_member(member.index))?;
            fs::create_dir_all(parent).map_err(|e| at(parent, e))?;
            commit
                .commit(&self.root.path().join(member.index.to_string()), &path)
                .map_err(|e| at(&path, e))?;
        }
        cancelled(cancel)?;
        NoReplace::default()
            .commit(&tree, output)
            .map_err(|e| at(output, e))?;
        Ok(self.members)
    }
}

struct ByteBudget(AtomicU64);
impl smartzip_core::OutputBudget for ByteBudget {
    fn reserve(&self, _files: u64, bytes: u64) -> Result<()> {
        self.0
            .try_update(Relaxed, Relaxed, |left| left.checked_sub(bytes))
            .map(|_| ())
            .map_err(|_| limit("session output byte limit exceeded"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Complete,
    Partial,
    Recovery { quarantine: bool },
}

fn matches_crc(path: &Path, entry: &ArchiveEntry, cancel: &CancellationToken) -> Result<bool> {
    use std::io::Read;
    let Some(native) = entry.native.as_ref() else {
        return Ok(false);
    };
    let (Some(false), Some(expected), Some(size)) =
        (native.encrypted, native.crc, entry.uncompressed_size)
    else {
        return Ok(false);
    };
    let meta = fs::symlink_metadata(path).map_err(|e| at(path, e))?;
    if !meta.is_file() || meta.len() != size {
        return Ok(false);
    }
    let mut file = fs::File::open(path).map_err(|e| at(path, e))?;
    let mut hash = crc32fast::Hasher::new();
    let mut block = vec![0; 128 * 1024];
    loop {
        cancelled(cancel)?;
        let n = file.read(&mut block).map_err(|e| at(path, e))?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
    }
    Ok(hash.finalize() == expected)
}

/// One selection only. A pause request is not an acknowledgement: the native
/// decoder must reach its gate and outstanding output must drain first.
pub struct StageControl {
    pause: tokio::sync::watch::Sender<bool>,
    parked: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for StageControl {
    fn default() -> Self {
        Self {
            pause: tokio::sync::watch::channel(false).0,
            parked: Arc::default(),
        }
    }
}

impl StageControl {
    pub fn pause(&self, value: bool) {
        self.pause.send_replace(value);
    }

    pub fn parked(&self) -> bool {
        self.parked.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl ArchiveSession {
    /// Controlled equivalent of stage() or stage_partial(). Use a fresh control
    /// per operation; no gate survives into later reads on the same catalog.
    pub async fn stage_controlled(
        &self,
        indices: &[u32],
        parent: &Path,
        partial: bool,
        cancel: CancellationToken,
        control: &StageControl,
    ) -> Result<VerifiedBatch> {
        let _guard = self.begin(&cancel).await?;
        let mode = if partial {
            Mode::Partial
        } else {
            Mode::Complete
        };
        self.decode_selection(indices, Some(parent), &cancel, mode, Some(control))
            .await
    }

    /// Decode selected regular files, never following archive links. Use a
    /// host-owned staging parent on the target filesystem for publication.
    pub async fn stage(
        &self,
        indices: &[u32],
        parent: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<VerifiedBatch> {
        let _guard = self.begin(&cancel).await?;
        self.stage_locked(indices, parent, &cancel).await
    }

    /// Like stage(), but independently proven members survive an unrelated
    /// item's failure. A batch is not a receipt: callers must inspect failed()
    /// and await publication before acknowledging any transfer.
    pub async fn stage_partial(
        &self,
        indices: &[u32],
        parent: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<VerifiedBatch> {
        let _guard = self.begin(&cancel).await?;
        self.decode_selection(indices, parent, &cancel, Mode::Partial, None)
            .await
    }

    /// Explicit recovery only. Keep eligible failed bytes inside the private
    /// staging directory for quarantine(), not for publish().
    pub async fn stage_recovery(
        &self,
        indices: &[u32],
        parent: &Path,
        quarantine: bool,
        cancel: CancellationToken,
    ) -> Result<VerifiedBatch> {
        let _guard = self.begin(&cancel).await?;
        self.decode_selection(
            indices,
            Some(parent),
            &cancel,
            Mode::Recovery { quarantine },
            None,
        )
        .await
    }

    pub(super) async fn stage_locked(
        &self,
        indices: &[u32],
        parent: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<VerifiedBatch> {
        self.decode_selection(indices, parent, cancel, Mode::Complete, None)
            .await
    }

    async fn decode_selection(
        &self,
        indices: &[u32],
        parent: Option<&Path>,
        cancel: &CancellationToken,
        mode: Mode,
        control: Option<&StageControl>,
    ) -> Result<VerifiedBatch> {
        let partial = mode != Mode::Complete;
        let quarantine = matches!(mode, Mode::Recovery { quarantine: true });
        if indices.is_empty() {
            return Err(limit("empty selection"));
        }
        let mut selection = Vec::with_capacity(indices.len());
        let mut seen = HashSet::new();
        let mut members = Vec::with_capacity(indices.len());
        let mut remaining = self.options.byte_limit;
        let mut failed = Vec::new();
        let mut recoverable = HashSet::new();
        for &index in indices {
            cancelled(cancel)?;
            if !seen.insert(index) {
                return Err(invalid_member(index));
            }
            let Some((entry, path)) = self.file(index).ok().and_then(|e| {
                crate::safety::safe_entry_path(e.path.to_string_lossy().as_bytes()).map(|p| (e, p))
            }) else {
                if !partial || index as usize >= self.listing.entries.len() {
                    return Err(invalid_member(index));
                }
                failed.push(MemberIssue {
                    index,
                    error: MemberProblem::InvalidMember,
                });
                continue;
            };
            remaining = remaining
                .checked_sub(entry.uncompressed_size.unwrap_or_default())
                .ok_or_else(|| limit("selection exceeds byte limit"))?;
            selection.push(self.reference(index)?.clone());
            members.push(StagedMember {
                index,
                path,
                size: 0,
            });
        }
        let mut builder = crate::safety::private_directory();
        builder.prefix(".smartzip-read-");
        let root = match parent {
            Some(p) => builder.tempdir_in(p),
            None => builder.tempdir(),
        }
        .map_err(|e| SmartZipError::io(parent.map(Path::to_owned), e))?;
        if selection.is_empty() {
            return Ok(VerifiedBatch {
                verified: Default::default(),
                root,
                members,
                failed,
                recoverable,
                structural_error: false,
            });
        }
        selection.sort_by_key(|e| e.index);
        let mut names = Names::new(root.path());
        for item in &members {
            if let Some(p) = item.path.parent() {
                names.directory(p);
            }
        }
        for item in &mut members {
            item.path = names.file(&item.path);
        }
        let ctx = self
            .context
            .clone()
            .with_cancellation(cancel.clone())
            .with_member_results()
            .with_output_budget(Arc::new(ByteBudget(AtomicU64::new(
                self.options.byte_limit,
            ))));
        let ctx = if let Some(control) = control {
            ctx.with_pause(control.pause.subscribe())
                .with_park_signal(control.parked.clone())
        } else {
            ctx
        };
        let mut backend = self.backend.clone();
        if quarantine {
            backend.quarantine = selection
                .iter()
                .filter_map(|item| {
                    let native = self.listing.entries[item.index as usize].native.as_ref()?;
                    (native.encrypted == Some(false)).then_some(item.index)
                })
                .collect();
        }
        let result = backend
            .extract_with_context(
                ExtractArchiveRequest {
                    archive: self.options.input.path.clone(),
                    output_dir: root.path().to_owned(),
                    selection: Some(selection),
                    format: self.options.format.clone(),
                    password: self.options.password.clone(),
                    encoding: self.options.encoding.clone(),
                },
                Arc::new(ctx),
            )
            .await?;
        cancelled(cancel)?;
        self.validate()?;
        let path = &self.options.input.path;
        let attempt = result
            .members
            .ok_or_else(|| SmartZipError::CorruptedArchive {
                path: path.clone(),
                detail: "no member results".into(),
            })?;
        let verified = attempt.verified.iter().copied().collect::<HashSet<_>>();
        let aggregate_only =
            attempt.error.is_some() && members.iter().all(|i| verified.contains(&i.index));
        if !partial && attempt.retry_password {
            return Err(SmartZipError::PasswordIndeterminate { path: path.clone() });
        }
        let stream_error = attempt
            .error
            .as_ref()
            .is_some_and(|e| !e.stream_errors.is_empty());
        if !partial && (attempt.error.is_some() || !attempt.failures.is_empty() || verified != seen)
        {
            if stream_error {
                return Err(at(path, io::Error::other("archive stream I/O error")));
            }
            return Err(SmartZipError::CorruptedArchive {
                path: path.clone(),
                detail: "selection did not fully verify".into(),
            });
        }
        // A missing central directory can produce a global failure with
        // successful local records. Only explicit recovery may salvage these,
        // and only with a second, independent check of each plaintext file.
        let mut independent = HashSet::new();
        if aggregate_only
            && matches!(mode, Mode::Recovery { .. })
            && !attempt.retry_password
            && !stream_error
            && attempt
                .error
                .as_ref()
                .is_some_and(|e| e.category == "corrupt_archive")
        {
            for item in &members {
                let file = root.path().join(item.index.to_string());
                if matches_crc(&file, self.file(item.index)?, cancel)? {
                    independent.insert(item.index);
                }
            }
        }
        members.retain(|item| {
            if (!aggregate_only || independent.contains(&item.index))
                && verified.contains(&item.index)
            {
                return true;
            }
            let code = attempt.failures.get(&item.index).copied();
            let protected = self.listing.entries[item.index as usize]
                .native
                .as_ref()
                .and_then(|n| n.encrypted);
            let error = if stream_error {
                MemberProblem::Io
            } else if code == Some(9) || (attempt.retry_password && protected != Some(false)) {
                MemberProblem::PasswordRequired
            } else if code == Some(1) {
                MemberProblem::Unsupported
            } else if code.is_some() || aggregate_only {
                MemberProblem::Corrupt
            } else {
                MemberProblem::Unchecked
            };
            if quarantine
                && error == MemberProblem::Corrupt
                && protected == Some(false)
                && !attempt.retry_password
                && !aggregate_only
                && matches!(code, Some(2 | 3 | 5))
            {
                recoverable.insert(item.index);
            }
            failed.push(MemberIssue {
                index: item.index,
                error,
            });
            false
        });
        for item in &mut members {
            let file = root.path().join(item.index.to_string());
            let meta = fs::symlink_metadata(&file).map_err(|e| at(&file, e))?;
            if !meta.is_file()
                || self
                    .file(item.index)?
                    .uncompressed_size
                    .is_some_and(|n| n != meta.len())
            {
                return Err(SmartZipError::CorruptedArchive {
                    path: path.clone(),
                    detail: "unexpected member size or type".into(),
                });
            }
            item.size = meta.len();
            self.backend.counters.disk.fetch_add(item.size, Relaxed);
        }
        Ok(VerifiedBatch {
            verified: Default::default(),
            root,
            members,
            failed,
            recoverable,
            structural_error: aggregate_only,
        })
    }
}
