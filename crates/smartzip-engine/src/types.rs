//! Request/result and candidate data types.

use serde::{Deserialize, Serialize};
use smartzip_archive::ArchiveListing;
use smartzip_core::{ArchiveFormat, EncodingMode, TaskEvent, TaskId};
use smartzip_passwords::PasswordCandidateRequest;
use smartzip_scanner::{EmbeddedArchiveFinding, ScannerConfig};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::interactive::EncodingConfirmationContext;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectRequest {
    pub path: PathBuf,
    pub scanner: ScannerConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectResult {
    pub task_id: TaskId,
    pub path: PathBuf,
    pub findings: Vec<EmbeddedArchiveFinding>,
    pub events: Vec<TaskEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectRequest {
    pub path: PathBuf,
    pub scanner: ScannerConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListArchiveRequest {
    pub path: PathBuf,
    pub scanner: ScannerConfig,
    pub encoding_mode: EncodingMode,
    pub password_candidates: PasswordCandidateRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileAwareDetectResult {
    pub scan_coverage: Option<smartzip_sdk::ScanCoverage>,
    pub payloads: Vec<smartzip_core::PayloadRef>,
    pub task_id: TaskId,
    pub path: PathBuf,
    pub detected_format: Option<ArchiveFormat>,
    pub embedded_findings: Vec<EmbeddedArchiveFinding>,
    pub embedded_count: usize,
    pub encrypted: Option<bool>,
    pub encoding: Option<String>,
    pub encoding_confidence: Option<f32>,
    pub needs_password: bool,
    pub known_password: bool,
    pub known_encoding: Option<String>,
    pub status: String,
    pub reason: Option<String>,
    pub events: Vec<TaskEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListArchiveResult {
    pub payload: Option<String>,
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub physical: smartzip_archive::PhysicalArchive,
    pub input: smartzip_core::ArchiveInput,
    pub task_id: TaskId,
    pub path: PathBuf,
    pub detected_format: Option<ArchiveFormat>,
    pub entries: smartzip_archive::ArchiveEntries,
    pub encrypted: Option<bool>,
    pub encoding: String,
    #[serde(default)]
    pub encoding_mode: EncodingMode,
    pub password_id: Option<i64>,
    pub used_password: bool,
    pub embedded_offset: Option<u64>,
    pub events: Vec<TaskEvent>,
}

pub(crate) struct PreparedArchive {
    pub(crate) zip_names:
        std::sync::OnceLock<Option<Arc<smartzip_archive::zip_names::NameCatalog>>>,
    pub(crate) candidate: ExtractionCandidate,
    pub(crate) archive_path: PathBuf,
    pub(crate) input: smartzip_core::ArchiveInput,
    pub(crate) sample_hash: Option<String>,
    pub(crate) sample_size: Option<i64>,
    pub(crate) known_hit: Option<crate::history::KnownArchiveHit>,
    pub(crate) encoding_mode: EncodingMode,
    pub(crate) zip_encoding_assessment: Option<EncodingConfirmationContext>,
}

/// The open reader owns any session-only credential. This result never goes
/// through the serializable CLI/list result or task persistence.
#[derive(Debug)]
pub struct OpenedArchive {
    pub path: PathBuf,
    pub encoding: String,
    pub catalog: smartzip_archive::session::OpenCatalog,
}

pub(crate) struct ArchiveAccessOutcome {
    pub(crate) header_password: Option<String>,
    pub(crate) encoding_mode: EncodingMode,
    pub(crate) listing: ArchiveListing,
    pub(crate) header_password_id: Option<i64>,
}

pub struct SmartZipEngine {
    pub(crate) payload: Option<String>,
    pub(crate) catalog_id: Option<String>,
    pub(crate) keep_incomplete: bool,
    pub(crate) nested_cleanup: Option<smartzip_config::Cleanup>,
    pub(crate) plan_options: crate::planning::PlanOptions,
    pub(crate) approved_roots: Option<crate::planning::Approval>,
    pub(crate) explicit_volumes: Option<Arc<crate::volumes::ExplicitVolumes>>,
    pub(crate) report_manifest: bool,
    pub(crate) task_manager: Option<Arc<crate::task_manager::TaskManager>>,
    pub(crate) run_policy: Option<Arc<crate::CompiledRunPolicy>>,
    pub(crate) cancellation: tokio_util::sync::CancellationToken,
    pub(crate) scanner: Arc<smartzip_scanner::EmbeddedScanner>,
    pub(crate) archive_recycler: ArchiveRecycleHandler,
    pub(crate) recycle_sources: bool,
}

pub type ArchiveRecycleHandler = Arc<dyn Fn(PathBuf) -> std::io::Result<()> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractWorkflowRequest {
    pub inputs: Vec<PathBuf>,
    pub output_dir: PathBuf,
    pub recursion_limit: Option<usize>,
    pub encoding_mode: EncodingMode,
    pub scanner: ScannerConfig,
    pub password_candidates: PasswordCandidateRequest,
    pub layout_policy: crate::layout::OutputLayoutPolicy,
    pub single_root_name_policy: crate::layout::SingleRootNamePolicy,
    pub embedded_scan_mode: smartzip_core::EmbeddedScanMode,
    /// Bypass the `known_files` dedup skip and re-extract even when this file
    /// was already extracted inside the dedup window.
    pub force: bool,
    #[serde(default)]
    pub limits: crate::budget::ExtractionLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionCandidate {
    pub path: PathBuf,
    pub relative_path: PathBuf,
    pub depth: usize,
    pub source: CandidateSource,
    pub detected_format: Option<ArchiveFormat>,
    pub embedded_offset: Option<u64>,
    pub embedded_size: Option<u64>,
}

impl ExtractionCandidate {
    pub fn root(path: PathBuf) -> Self {
        let relative_path = crate::nested::archive_output_name(&path);
        Self {
            path,
            relative_path,
            depth: 0,
            source: CandidateSource::RootInput,
            detected_format: None,
            embedded_offset: None,
            embedded_size: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CandidateSource {
    RootInput,
    ExtractedFile,
    EmbeddedFinding,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractWorkflowResult {
    /// Admitted work, including failed attempts. None for unmetered direct output.
    pub usage: Option<crate::budget::Usage>,
    pub status: crate::history::TaskCompletionStatus,
    pub failed_count: usize,
    pub task_id: TaskId,
    pub processed: Vec<ExtractionCandidate>,
    pub skipped: Vec<ExtractionCandidate>,
    pub enqueued: Vec<ExtractionCandidate>,
    pub archive_results: Vec<ArchiveResult>,
    pub duplicates: Vec<DuplicateArchive>,
    pub not_executed: Vec<ExtractionCandidate>,
    pub events: Vec<TaskEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchiveResult {
    pub payload: Option<String>,
    pub catalog_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub payloads: Vec<smartzip_core::PayloadRef>,
    pub candidate: ExtractionCandidate,
    pub status: String,
    pub output: Option<PathBuf>,
    pub written: usize,
    pub incremental: usize,
    pub incremental_basis: Option<String>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_error: Option<smartzip_archive::types::BackendFailure>,
    pub member_failures: Vec<MemberFailure>,
    pub names: Vec<NameMapping>,
    pub volumes: Vec<PathBuf>,
    pub password_ids: Vec<i64>,
    pub encoding: Option<String>,
    pub duplicate: Option<DuplicateArchive>,
    pub parent: Option<PathBuf>,
    pub sample_hash: Option<String>,
    pub sample_size: Option<i64>,
    pub encoding_confirmed: bool,
    pub selected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Vec<MemberResult>>,
    pub physical: smartzip_archive::PhysicalArchive,
}

impl ArchiveResult {
    pub(crate) fn new(candidate: ExtractionCandidate, status: &str) -> Self {
        Self {
            candidate,
            payloads: vec![],
            payload: None,
            catalog_id: None,
            status: status.into(),
            output: None,
            written: 0,
            incremental: 0,
            incremental_basis: None,
            error: None,
            error_category: None,
            backend_error: None,
            member_failures: vec![],
            names: vec![],
            volumes: vec![],
            password_ids: vec![],
            encoding: None,
            duplicate: None,
            parent: None,
            sample_hash: None,
            sample_size: None,
            encoding_confirmed: false,
            physical: Default::default(),
            selected: false,
            manifest: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberFailure {
    pub path: PathBuf,
    /// Isolated bytes, never a successful output or an incremental candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_path: Option<PathBuf>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_code: Option<i32>,
    #[serde(default)]
    pub category: String,
}
impl MemberFailure {
    pub(crate) fn new(path: &Path, reason: &str) -> Self {
        Self {
            path: path.into(),
            incomplete_path: None,
            reason: reason.into(),
            index: None,
            native_code: None,
            category: "member_error".into(),
        }
    }

    pub(crate) fn for_entry(
        entry: &smartzip_archive::ArchiveEntry,
        category: &str,
        reason: &str,
    ) -> Self {
        Self {
            index: entry.native.as_ref().map(|n| n.reference.index),
            category: category.into(),
            ..Self::new(&entry.path, reason)
        }
    }

    pub(crate) fn from_error(
        entry: &smartzip_archive::ArchiveEntry,
        error: &smartzip_core::SmartZipError,
    ) -> Self {
        Self::for_entry(entry, error.category(), &error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NameMapping {
    pub original: PathBuf,
    pub relative: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DuplicateArchive {
    pub path: PathBuf,
    /// None is local. A remote output is a display label, never a file locator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_device: Option<String>,
    pub last_success_at: String,
    pub output: Option<PathBuf>,
    pub basis: String,
    pub pending: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberResult {
    /// Intended for the receiver, rather than only an expanded carrier.
    pub deliver: bool,
    /// Still expected on disk after this task's cleanup.
    pub present: bool,
    pub index: Option<u32>,
    pub original: PathBuf,
    pub output: Option<PathBuf>,
    pub status: String,
}
