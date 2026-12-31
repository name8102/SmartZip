//! Thin facade for SmartZip archive workflows.
//!
//! The facade owns caller-injected dependencies and delegates capability work
//! to the private workflow modules. Public request/result types are re-exported
//! as the workflow interface.

pub mod container;
pub mod detect;
pub mod embedded;
pub mod embedded_zip;
pub mod history;
pub mod integrity;
pub mod layout;
mod member_output;
pub mod payload;
pub mod planning;
pub mod root_inputs;
mod source_cleanup;
mod storage_admission;
pub mod task_manager;

mod access;
mod backend_util;
pub mod budget;
mod encoding_flow;
pub use encoding_flow::assess_zip_names;
mod events;
mod extract_workflow;
pub mod interactive;
mod nested;
mod password_order;
mod policy;
mod prepared_extract;
pub mod run_policy;
mod run_services;
pub use prepared_extract::PreparedExtractTask;
pub use run_policy::CompiledRunPolicy;
pub use run_services::RunServices;
mod test_reduce;
mod test_workflow;
mod types;
pub mod volumes;
mod workflow;

use smartzip_archive::ArchiveExecutor;
use smartzip_passwords::PasswordService;
use smartzip_scanner::{EmbeddedScanner, ScannerConfig};
use std::sync::Arc;

pub use events::TaskEventListener;
pub use interactive::{
    DuplicateChoice, EmbeddedSelectionChoice, EncodingConfirmationChoice,
    EncodingConfirmationContext, InteractiveDuplicatePrompter, InteractiveEmbeddedPrompter,
    InteractiveEncodingPrompter, InteractiveOutputPrompter, InteractivePasswordPrompter,
    OutputCollisionStrategy,
};
pub use nested::format_from_extension;
pub use test_workflow::{DiagnoseMode, TestWorkflowRequest, TestWorkflowResult};
pub use types::{
    ArchiveRecycleHandler, CandidateSource, DetectRequest, DetectResult, DuplicateArchive,
    ExtractWorkflowRequest, ExtractWorkflowResult, ExtractionCandidate, FileAwareDetectResult,
    InspectRequest, ListArchiveRequest, ListArchiveResult, OpenedArchive, SmartZipEngine,
};

/// Interactive choices for one extraction; absent callbacks retain existing defaults.
#[derive(Default, Clone, Copy)]
pub struct ExtractInteraction<'a> {
    pub password: Option<&'a dyn InteractivePasswordPrompter>,
    pub output: Option<&'a dyn InteractiveOutputPrompter>,
    pub embedded: Option<&'a dyn InteractiveEmbeddedPrompter>,
    pub encoding: Option<&'a dyn InteractiveEncodingPrompter>,
    pub duplicate: Option<&'a dyn InteractiveDuplicatePrompter>,
}

/// Live events and best-effort history recording.
#[derive(Default)]
pub struct ExtractObserver<'a> {
    pub listener: Option<TaskEventListener>,
    pub history: Option<&'a dyn history::TaskHistoryRecorder>,
}

impl SmartZipEngine {
    pub async fn test_archives(
        &self,
        backend: &dyn ArchiveExecutor,
        passwords: &PasswordService<'_>,
        request: TestWorkflowRequest,
        password_prompter: Option<&dyn InteractivePasswordPrompter>,
        listener: Option<TaskEventListener>,
        history: Option<&dyn history::TaskHistoryRecorder>,
    ) -> smartzip_core::Result<TestWorkflowResult> {
        test_workflow::run(
            self,
            backend,
            passwords,
            request,
            password_prompter,
            listener,
            history,
        )
        .await
    }
    pub fn with_cancellation_token(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancellation = token;
        self
    }

    pub fn new(scanner: EmbeddedScanner) -> Self {
        Self {
            scanner: Arc::new(scanner),
            payload: None,
            catalog_id: None,
            explicit_volumes: None,
            plan_options: Default::default(),
            nested_cleanup: None,
            keep_incomplete: false,
            run_policy: None,
            cancellation: tokio_util::sync::CancellationToken::new(),
            archive_recycler: Arc::new(smartzip_platform::move_to_trash),
            recycle_sources: false,
            task_manager: None,
            report_manifest: false,
        }
    }

    /// Re-resolve an opaque discovery choice before opening the selected root.
    pub fn with_payload(mut self, id: Option<String>) -> Self {
        self.payload = id;
        self
    }

    /// Reject stale indices before writing any member.
    pub fn with_catalog_id(mut self, id: Option<String>) -> Self {
        self.catalog_id = id;
        self
    }

    /// Bind a single root to these parts only. Nested archives use their own resolver.
    pub fn with_explicit_volumes(mut self, volumes: volumes::ExplicitVolumes) -> Self {
        self.explicit_volumes = Some(Arc::new(volumes));
        self
    }

    pub fn with_run_policy(mut self, policy: CompiledRunPolicy) -> Self {
        self.run_policy = Some(Arc::new(policy));
        self
    }

    pub fn with_task_manager(mut self, manager: Arc<task_manager::TaskManager>) -> Self {
        self.task_manager = Some(manager);
        self
    }

    pub fn with_plan_options(mut self, options: planning::PlanOptions) -> Self {
        self.plan_options = options;
        self
    }

    /// Opt in to retaining nonempty plaintext data failures separately from
    /// verified output. Services and unattended SDK integrations default off.
    pub fn with_incomplete_retention(mut self, enabled: bool) -> Self {
        self.keep_incomplete = enabled;
        self
    }

    pub fn with_manifest(mut self, enabled: bool) -> Self {
        self.report_manifest = enabled;
        self
    }

    /// Recycle each fully successful logical root and its actual volume group.
    pub fn with_source_recycling(mut self, enabled: bool) -> Self {
        self.recycle_sources = enabled;
        self
    }

    /// Override recycling for sources and successfully processed nested archives.
    pub fn with_nested_cleanup(mut self, action: smartzip_config::Cleanup) -> Self {
        self.nested_cleanup = Some(action);
        self
    }

    pub fn with_archive_recycler(mut self, archive_recycler: ArchiveRecycleHandler) -> Self {
        self.archive_recycler = archive_recycler;
        self
    }

    pub fn with_scanner_config(config: ScannerConfig) -> Self {
        Self::new(EmbeddedScanner::new(config))
    }

    pub fn detect(&self, request: DetectRequest) -> std::io::Result<DetectResult> {
        workflow::detect(&self.scanner, request)
    }

    /// Inspect an archive without constructing a password service.
    pub async fn inspect(
        &self,
        backend: &dyn ArchiveExecutor,
        request: InspectRequest,
        listener: Option<TaskEventListener>,
        history: Option<&dyn history::TaskHistoryRecorder>,
    ) -> smartzip_core::Result<FileAwareDetectResult> {
        workflow::inspect_file_with_listener(
            self.cancellation.clone(),
            self.run_policy.as_deref(),
            self.explicit_volumes.as_deref(),
            backend,
            request,
            listener,
            history,
        )
        .await
    }

    pub async fn list_archive_with_listener_interactive(
        &self,
        backend: &dyn ArchiveExecutor,
        passwords: &PasswordService<'_>,
        request: ListArchiveRequest,
        password_prompter: Option<&dyn InteractivePasswordPrompter>,
        encoding_prompter: Option<&dyn InteractiveEncodingPrompter>,
        listener: Option<TaskEventListener>,
        history: Option<&dyn history::TaskHistoryRecorder>,
    ) -> smartzip_core::Result<ListArchiveResult> {
        workflow::list_archive_with_listener_interactive(
            self.cancellation.clone(),
            self.run_policy.as_deref(),
            self.explicit_volumes.as_deref(),
            self.payload.as_deref(),
            backend,
            passwords,
            request,
            password_prompter,
            encoding_prompter,
            listener,
            history,
        )
        .await
        .map(|(listing, _)| listing)
    }

    /// Resolve the input (including embedded offsets, volume names and
    /// encoding) once, then hand its still-open native session to the host.
    pub async fn open_archive(
        &self,
        backend: &smartzip_archive::BackendRouter,
        passwords: &PasswordService<'_>,
        request: ListArchiveRequest,
        password_prompter: Option<&dyn InteractivePasswordPrompter>,
        encoding_prompter: Option<&dyn InteractiveEncodingPrompter>,
        listener: Option<TaskEventListener>,
        history: Option<&dyn history::TaskHistoryRecorder>,
    ) -> smartzip_core::Result<OpenedArchive> {
        let supplied = match request.password_candidates.manual.as_slice() {
            [key] => Some(key.clone()),
            _ => None,
        };
        let (result, header) = workflow::list_archive_with_listener_interactive(
            self.cancellation.clone(),
            self.run_policy.as_deref(),
            self.explicit_volumes.as_deref(),
            self.payload.as_deref(),
            backend,
            passwords,
            request,
            password_prompter,
            encoding_prompter,
            listener,
            history,
        )
        .await?;
        let mut options = smartzip_archive::session::OpenOptions::new(result.input);
        options.password = header.or(supplied);
        options.format = result.detected_format.clone();
        options.encoding = result.encoding_mode;
        let listing = smartzip_archive::ArchiveListing {
            format: result.detected_format,
            physical: result.physical,
            header_password_verified: result.used_password,
            entries: result.entries,
        };
        let catalog = backend.attach_catalog(options, result.task_id, listing)?;
        Ok(OpenedArchive {
            path: result.path,
            encoding: result.encoding,
            catalog,
        })
    }

    /// Execute an extraction with explicit interaction and observation hooks.
    pub async fn extract(
        &self,
        backend: &dyn ArchiveExecutor,
        passwords: &PasswordService<'_>,
        request: ExtractWorkflowRequest,
        interaction: ExtractInteraction<'_>,
        observer: ExtractObserver<'_>,
    ) -> smartzip_core::Result<ExtractWorkflowResult> {
        let request = if let Some(policy) = &self.run_policy {
            policy
                .resolve_request(request)
                .map_err(|error| smartzip_core::SmartZipError::io(None, error))?
        } else {
            request
        };
        extract_workflow::run(
            self,
            smartzip_core::TaskId::new(),
            backend,
            passwords,
            request,
            interaction,
            observer,
        )
        .await
    }
}

impl Default for SmartZipEngine {
    fn default() -> Self {
        Self::new(EmbeddedScanner::default())
    }
}
