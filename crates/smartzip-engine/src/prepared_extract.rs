//! A resolved extraction request, shared by both frontends.
use crate::{
    CompiledRunPolicy, ExtractInteraction, ExtractObserver, ExtractWorkflowRequest,
    ExtractWorkflowResult, SmartZipEngine,
};
use smartzip_archive::ArchiveExecutor;
use smartzip_core::TaskId;

impl ExtractWorkflowRequest {
    /// Frontends supply user choices only. The policy applies layout, limits,
    /// recursion and encoding when preparing either a preview or execution.
    pub fn from_inputs(
        inputs: Vec<std::path::PathBuf>,
        output: Option<std::path::PathBuf>,
        password_candidates: smartzip_passwords::PasswordCandidateRequest,
        force: bool,
    ) -> std::io::Result<Self> {
        let first = inputs
            .first()
            .ok_or_else(|| std::io::Error::other("no input archives"))?;
        let output_dir = match output {
            Some(output) => output,
            None => std::path::absolute(first)?
                .parent()
                .ok_or_else(|| std::io::Error::other("missing input directory"))?
                .to_owned(),
        };
        Ok(Self {
            inputs,
            output_dir,
            password_candidates,
            force,
            recursion_limit: None,
            encoding_mode: smartzip_core::EncodingMode::Auto,
            scanner: Default::default(),
            layout_policy: Default::default(),
            single_root_name_policy: Default::default(),
            embedded_scan_mode: Default::default(),
            limits: Default::default(),
        })
    }
}

impl SmartZipEngine {
    pub fn with_parts(
        self,
        roots: &[std::path::PathBuf],
        parts: Vec<std::path::PathBuf>,
    ) -> std::io::Result<Self> {
        if parts.is_empty() {
            return Ok(self);
        }
        let [first] = roots else {
            return Err(std::io::Error::other(
                "explicit volumes require exactly one first part",
            ));
        };
        let paths = std::iter::once(first.clone()).chain(parts).collect();
        Ok(self.with_explicit_volumes(crate::volumes::ExplicitVolumes::ordered(paths)?))
    }
}

pub struct PreparedExtractTask {
    policy: CompiledRunPolicy,
    request: ExtractWorkflowRequest,
    task_id: TaskId,
}

impl PreparedExtractTask {
    pub fn new(
        policy: CompiledRunPolicy,
        request: ExtractWorkflowRequest,
    ) -> std::io::Result<Self> {
        Ok(Self {
            request: policy.resolve_request(request)?,
            policy,
            task_id: TaskId::new(),
        })
    }

    pub fn with_task_id(mut self, task_id: TaskId) -> Self {
        self.task_id = task_id;
        self
    }

    pub async fn run(
        self,
        engine: SmartZipEngine,
        backend: &dyn ArchiveExecutor,
        connection: Option<&rusqlite::Connection>,
        interaction: ExtractInteraction<'_>,
        observer: ExtractObserver<'_>,
    ) -> smartzip_core::Result<ExtractWorkflowResult> {
        let services = self.policy.services(connection);
        let stores = services.stores();
        let observer = ExtractObserver {
            listener: observer.listener,
            history: observer
                .history
                .or(services.has_stores().then_some(&stores)),
        };
        crate::extract_workflow::run(
            &engine.with_run_policy(self.policy),
            self.task_id,
            backend,
            &services.passwords,
            self.request,
            interaction,
            observer,
        )
        .await
    }
}
