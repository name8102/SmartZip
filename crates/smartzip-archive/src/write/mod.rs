//! Archive creation, replacement and editing. Only the worker loads a native writer.
//! A request is in-memory execution state; never persist it (it can hold passwords).
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WriteRequest {
    /// Existing archive to edit or convert. None creates a new archive.
    pub source: Option<Source>,
    pub output: PathBuf,
    /// Files/directories added under their basenames after the edits.
    pub inputs: Vec<PathBuf>,
    pub options: WriteOptions,
    pub edits: Vec<Edit>,
    /// Required even for an in-place update.
    pub replace: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Source {
    pub path: PathBuf,
    #[serde(default)]
    pub name_rules: smartzip_encoding::NameRules,
    pub password: Option<String>,
    /// Capture when opening the original, not at save time.
    pub version: Version,
    #[serde(default)]
    pub remaining_volumes: Vec<(PathBuf, Version)>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub bytes: u64,
    pub modified: std::time::SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Version {
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(&std::fs::symlink_metadata(path)?)
    }

    pub fn from_metadata(m: &std::fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if !m.is_file() {
            return Err(invalid("expected a regular file"));
        }
        Ok(Self {
            bytes: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            device: m.dev(),
            #[cfg(unix)]
            inode: m.ino(),
            #[cfg(unix)]
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

impl Source {
    pub fn capture(path: impl Into<PathBuf>, password: Option<String>) -> io::Result<Self> {
        let path = path.into();
        let version = Version::read(&path)?;
        let remaining_volumes = parts_after_first(&path)?;
        Ok(Self {
            path,
            password,
            version,
            remaining_volumes,
            name_rules: Default::default(),
        })
    }
    /// Never expand a session's authority by discovering more parts at save
    /// time. Publication can replace only a conventional, contiguous .001 set.
    pub(crate) fn capture_input(
        input: &smartzip_core::ArchiveInput,
        password: Option<String>,
    ) -> io::Result<Self> {
        let path = input.path.clone();
        let version = Version::read(&path)?;
        let mut remaining_volumes = Vec::new();
        if !input.volumes.is_empty() {
            let mut ordered = input
                .volumes
                .iter()
                .map(|(name, part)| {
                    let number = name
                        .rsplit_once('.')
                        .and_then(|(_, ext)| ext.parse::<usize>().ok());
                    (number, part)
                })
                .collect::<Vec<_>>();
            ordered.sort_by_key(|(number, _)| *number);
            if ordered[0].1 != &path {
                return Err(invalid("entrypoint is not the first physical part"));
            }
            if ordered.len() > 1 {
                let base = path.with_extension("");
                for (i, (number, part)) in ordered.into_iter().enumerate() {
                    if number != Some(i + 1) || *part != part_name(&base, i + 1) {
                        return Err(invalid(
                            "renamed or native spanned volumes cannot be replaced",
                        ));
                    }
                    if i > 0 {
                        remaining_volumes.push((part.clone(), Version::read(part)?));
                    }
                }
            }
        }
        Ok(Self {
            path,
            password,
            version,
            remaining_volumes,
            name_rules: Default::default(),
        })
    }

    pub fn check(&self) -> io::Result<()> {
        if Version::read(&self.path)? != self.version
            || parts_after_first(&self.path)? != self.remaining_volumes
        {
            return Err(invalid("source archive changed; reopen before saving"));
        }
        Ok(())
    }
}

/// Original member indices never depend on sort order or the displayed spelling.
/// To rename a directory tree, use a batch containing the affected indices.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    Delete { index: u32 },
    Rename { index: u32, name: String },
    Copy { index: u32, name: String },
    Replace { index: u32, path: PathBuf },
    Add { path: PathBuf, name: String },
    Mkdir { name: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EditHistory<T = Edit> {
    applied: Vec<Vec<T>>,
    undone: Vec<Vec<T>>,
}
impl<T> Default for EditHistory<T> {
    fn default() -> Self {
        Self {
            applied: vec![],
            undone: vec![],
        }
    }
}
impl<T> EditHistory<T> {
    pub fn push(&mut self, edits: Vec<T>) {
        if !edits.is_empty() {
            self.applied.push(edits);
            self.undone.clear();
        }
    }
    pub fn undo(&mut self) -> bool {
        if let Some(v) = self.applied.pop() {
            self.undone.push(v);
            true
        } else {
            false
        }
    }
    pub fn redo(&mut self) -> bool {
        if let Some(v) = self.undone.pop() {
            self.applied.push(v);
            true
        } else {
            false
        }
    }
    pub fn can_undo(&self) -> bool {
        !self.applied.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.undone.is_empty()
    }
    pub fn applied(&self) -> impl Iterator<Item = &T> {
        self.applied.iter().flatten()
    }
    pub fn edits(&self) -> Vec<T>
    where
        T: Clone,
    {
        self.applied().cloned().collect()
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    #[default]
    AddOrReplace,
    Newer,
    ExistingOnly,
    NewOnly,
}
impl UpdateMode {
    /// `None` means there is no existing member. Otherwise, the comparison
    /// is the incoming modification time relative to the archived time.
    pub fn accepts(self, incoming: Option<std::cmp::Ordering>) -> bool {
        match self {
            Self::AddOrReplace => true,
            Self::Newer => incoming.is_none_or(|order| order.is_gt()),
            Self::ExistingOnly => incoming.is_some(),
            Self::NewOnly => incoming.is_none(),
        }
    }
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grouping {
    #[default]
    Together,
    Separate,
    ByDirectory,
}

/// Format names accepted by both the SDK and CLI. Single streams require one file.
mod capabilities;
pub use capabilities::{capabilities, Capabilities, CAPABILITIES, FORMATS};
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WriteOptions {
    /// Lower-case, or empty to infer from output extension.
    pub format: String,
    pub level: Option<u8>,
    pub method: Option<String>,
    pub dictionary_bytes: Option<u64>,
    pub threads: Option<u32>,
    pub solid: Option<bool>,
    pub volume_bytes: Option<u64>,
    pub password: Option<String>,
    pub encrypt_headers: Option<bool>,
    /// Explicitly authorize cleartext output for an encrypted source.
    pub decrypt: bool,
    pub comment: Option<String>,
    pub update: UpdateMode,
    pub files_only: bool,
    /// Match input member paths (before flattening, stripping roots and prefixing).
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub prefix: String,
    pub contents_only: bool,
    pub flatten: bool,
    /// Recompress even unchanged members.
    pub recompress: bool,
    /// Extra ISetProperties parameters. No paths, credentials or shell commands.
    pub properties: BTreeMap<String, String>,
    /// Limit intermediate decompression for conversion and copies.
    pub max_unpacked_bytes: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteProgress {
    pub phase: String,
    pub completed: u64,
    pub total: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteReport {
    pub outputs: Vec<PathBuf>,
    pub members: u64,
    pub bytes: u64,
    pub warnings: Vec<String>,
}

fn invalid(s: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, s.into())
}

mod compare;
pub use compare::{compare, Comparison, Difference};
mod options;
mod plan;
pub use plan::name as member_name;
mod publish;
mod recovery;
mod worker;
mod zip;
pub use options::{format_for, plan_batch, plan_batch_named};
pub use recovery::{
    cleanup_residue, known_residues, list_residues, recover, SaveResidue, SaveState,
};
use std::{fs, process::Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
#[doc(hidden)]
pub use worker::run;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub members: Vec<Member>,
    pub comment: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Member {
    pub original_index: Option<u32>,
    pub name: String,
    pub directory: bool,
    pub symlink: bool,
    pub unix_mode: Option<u32>,
    pub size: u64,
    pub modified: Option<u64>,
    pub crc32: Option<u32>,
    pub blake3: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Job {
    request: WriteRequest,
    stage: PathBuf,
    receipt: PathBuf,
    manifest: bool,
    inspect: bool,
    #[serde(default)]
    digest: bool,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Progress(WriteProgress),
    Manifest(Manifest),
    Done(WriteReport),
    Error(String),
    StorageFull(String),
}

async fn call(
    job: Job,
    cancel: &CancellationToken,
    progress: impl Fn(WriteProgress) + Send,
) -> io::Result<Event> {
    let bin = crate::sevenzip::worker_path().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "missing smartzip-archive-worker")
    })?;
    let data =
        serde_json::to_vec(&job).map_err(|_| invalid("archive paths must be valid UTF-8"))?;
    let mut child = Command::new(bin)
        .arg("--write")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let exchange = async {
        stdin.write_all(&data).await?;
        // The newline frames one request. Keep the input pipe open as the
        // parent's liveness signal, even during a long native call.
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        let mut result = None;
        while let Some(line) = output.next_line().await? {
            match serde_json::from_str::<Event>(&line)
                .map_err(|_| io::Error::other("bad write worker reply"))?
            {
                Event::Progress(p) => progress(p),
                event => result = Some(event),
            }
        }
        Ok::<_, io::Error>(result)
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        reply = exchange => Some(reply?),
    };
    let Some(result) = result else {
        drop(stdin);
        if tokio::time::timeout(std::time::Duration::from_secs(1), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
        return Err(cancelled());
    };
    let status = child.wait().await?;
    match result {
        Some(Event::Error(msg)) => Err(io::Error::other(msg)),
        Some(Event::StorageFull(msg)) => Err(io::Error::new(io::ErrorKind::StorageFull, msg)),
        Some(e) if status.success() => Ok(e),
        _ => Err(io::Error::other(format!(
            "write worker exited without a complete result: {status}"
        ))),
    }
}

fn private_dir(parent: &Path) -> io::Result<tempfile::TempDir> {
    crate::safety::private_directory()
        .prefix(".smartzip-save-")
        .rand_bytes(16)
        .tempdir_in(parent)
}
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "archive write cancelled")
}

/// Read original names, indices, checksums and (for ZIP) the archive comment.
pub async fn inspect(source: Source, cancel: CancellationToken) -> io::Result<Manifest> {
    let req = WriteRequest {
        source: Some(source),
        ..Default::default()
    };
    manifest(req, true, false, cancel).await
}
/// Resolve additions and pending edits without publishing an archive.
pub async fn preview(request: WriteRequest, cancel: CancellationToken) -> io::Result<Manifest> {
    manifest(request, false, false, cancel).await
}
pub async fn verified_manifest(source: Source, cancel: CancellationToken) -> io::Result<Manifest> {
    manifest(
        WriteRequest {
            source: Some(source),
            ..Default::default()
        },
        true,
        true,
        cancel,
    )
    .await
}
async fn manifest(
    request: WriteRequest,
    inspect: bool,
    digest: bool,
    cancel: CancellationToken,
) -> io::Result<Manifest> {
    let workspace =
        tokio::task::spawn_blocking(|| recovery::Workspace::new(&std::env::temp_dir(), None))
            .await??;
    match call(
        Job {
            request,
            stage: workspace.path().to_owned(),
            receipt: workspace.receipt(),
            manifest: true,
            inspect,
            digest,
        },
        &cancel,
        |_| {},
    )
    .await?
    {
        Event::Manifest(m) => Ok(m),
        _ => Err(io::Error::other("missing archive manifest")),
    }
}

/// Prepare and verify in an isolated process, then publish on the parent side.
/// Cancelling during the final commit does not interrupt an atomic replacement.
pub async fn execute(
    request: WriteRequest,
    cancel: CancellationToken,
    progress: impl Fn(WriteProgress) + Send,
) -> io::Result<WriteReport> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let (transaction, request) =
        tokio::task::spawn_blocking(move || publish::Transaction::begin(request)).await??;
    let job = Job {
        request,
        stage: transaction.path().to_owned(),
        receipt: transaction.receipt(),
        manifest: false,
        inspect: false,
        digest: false,
    };
    let Event::Done(report) = call(job, &cancel, progress).await? else {
        return Err(io::Error::other("missing archive output"));
    };
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    tokio::task::spawn_blocking(move || transaction.commit(report, cancel)).await?
}

fn part_name(base: &Path, n: usize) -> PathBuf {
    let mut path = base.as_os_str().to_owned();
    path.push(format!(".{n:03}"));
    path.into()
}

fn existing(path: &Path) -> io::Result<Option<Version>> {
    match Version::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}
fn parts_after_first(path: &Path) -> io::Result<Vec<(PathBuf, Version)>> {
    let mut parts = Vec::new();
    if path.extension().is_some_and(|e| e == "001") {
        let base = path.with_extension("");
        for i in 2..=100_001 {
            let p = part_name(&base, i);
            let Some(v) = existing(&p)? else { break };
            if i == 100_001 {
                return Err(invalid("too many volumes"));
            }
            parts.push((p, v));
        }
    }
    Ok(parts)
}
