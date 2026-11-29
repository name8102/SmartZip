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
pub mod layout;
mod member_output;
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
    InspectRequest, ListArchiveRequest, ListArchiveResult, SmartZipEngine,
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
            run_policy: None,
            cancellation: tokio_util::sync::CancellationToken::new(),
            archive_recycler: Arc::new(smartzip_platform::move_to_trash),
            recycle_sources: false,
            task_manager: None,
            member_selection: Vec::new(),
            report_manifest: false,
        }
    }

    pub fn with_run_policy(mut self, policy: CompiledRunPolicy) -> Self {
        self.run_policy = Some(Arc::new(policy));
        self
    }

    pub fn with_task_manager(mut self, manager: Arc<task_manager::TaskManager>) -> Self {
        self.task_manager = Some(manager);
        self
    }

    pub fn with_member_selection(mut self, mut indices: Vec<u32>) -> Self {
        indices.sort_unstable();
        indices.dedup();
        self.member_selection = indices;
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
            backend,
            passwords,
            request,
            password_prompter,
            encoding_prompter,
            listener,
            history,
        )
        .await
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
