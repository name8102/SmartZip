//! A resolved extraction request, shared by both frontends.
use crate::{
    CompiledRunPolicy, ExtractInteraction, ExtractObserver, ExtractWorkflowRequest,
    ExtractWorkflowResult, SmartZipEngine,
};
use smartzip_archive::ArchiveExecutor;
use smartzip_core::TaskId;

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
