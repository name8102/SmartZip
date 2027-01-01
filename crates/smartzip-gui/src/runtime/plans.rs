//! A path preview consumes exactly the inputs of execution. Only the binding
//! (not the live decoder, staged bytes, output approvals or password) is durable.
use super::*;
use crate::archive_browser::ArchiveView;
use serde::{Deserialize, Serialize};
use smartzip_archive::session::ArchiveSession;
pub(crate) use smartzip_engine::planning::Preview;
use smartzip_engine::planning::SessionBinding;
use smartzip_passwords::{PasswordCandidate, PasswordCandidateRequest, PasswordService};

pub(crate) struct OpenSelection {
    session: Arc<ArchiveSession>,
    // Keep a nested source alive even if its tab is closed.
    _guard: Arc<ArchiveView>,
}
impl PartialEq for OpenSelection {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for OpenSelection {}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Selection {
    #[serde(flatten)]
    pub binding: SessionBinding,
    #[serde(skip)]
    pub live: Option<Arc<OpenSelection>>,
}
impl Selection {
    pub fn bind(
        session: Arc<ArchiveSession>,
        guard: Arc<ArchiveView>,
        temporary_source: bool,
    ) -> Self {
        Self {
            binding: SessionBinding::new(&session, temporary_source),
            live: Some(Arc::new(OpenSelection {
                session,
                _guard: guard,
            })),
        }
    }
}

fn selection_candidates(
    request: &JobRequest,
    passwords: &PasswordService<'_>,
) -> Result<Vec<PasswordCandidate>, Box<dyn std::error::Error>> {
    Ok(passwords.ranked_candidates(PasswordCandidateRequest {
        manual: request.settings.passwords.clone(),
        include_empty: false,
    })?)
}

pub(super) fn extraction_request(
    req: &JobRequest,
) -> std::io::Result<smartzip_engine::ExtractWorkflowRequest> {
    smartzip_engine::ExtractWorkflowRequest::from_inputs(
        req.paths.clone(),
        req.settings.output.clone(),
        PasswordCandidateRequest {
            manual: req.settings.passwords.clone(),
            include_empty: true,
        },
        req.settings.force,
    )
}
pub(super) fn configured(
    engine: SmartZipEngine,
    request: &JobRequest,
) -> std::io::Result<SmartZipEngine> {
    let mut engine = engine.with_parts(&request.paths, request.settings.tools.volumes.clone())?;
    if let Some(plan) = &request.settings.plan {
        engine = engine.with_draft(plan.clone(), request.settings.approval.clone());
    }
    Ok(engine)
}

/// Previews never record credentials, open a writable database or publish files.
pub(crate) fn preview(
    request: &JobRequest,
    exact: bool,
    cancel: CancellationToken,
) -> Result<Preview, String> {
    let rt = io_runtime()?;
    let result: Result<_, Box<dyn std::error::Error>> = rt.block_on(async {
        let policy = load_policy(request)?;
        let target = request
            .settings
            .output
            .as_deref()
            .ok_or("请先选择输出目录")?;
        if let Some(selection) = &request.settings.selection {
            if exact {
                return Err("精确预览需要单个完整归档".into());
            }
            let candidates = if selection.live.is_some() {
                Vec::new()
            } else {
                let db = open_database(&policy, true)?;
                let services =
                    policy.services(db.as_ref().map(smartzip_db::SmartZipDb::connection));
                selection_candidates(request, &services.passwords)?
            };
            return Ok(selection
                .binding
                .preview(
                    selection.live.as_ref().map(|s| s.session.clone()),
                    target,
                    request.settings.plan.clone().unwrap_or_default(),
                    &candidates,
                    policy.values().limits.max_output_bytes,
                    cancel,
                )
                .await?);
        }
        let mut engine = SmartZipEngine::default()
            .with_parts(&request.paths, request.settings.tools.volumes.clone())?
            .with_run_policy(policy)
            .with_cancellation_token(cancel);
        if let Some(plan) = &request.settings.plan {
            engine = engine.with_plan_options(plan.clone());
        }
        Ok(engine
            .preview(
                &smartzip_archive::BackendRouter::native()?,
                extraction_request(request)?,
                Default::default(),
                exact,
            )
            .await?)
    });
    result.map_err(|e| e.to_string())
}

pub(super) async fn execute(
    request: &JobRequest,
    cancel: CancellationToken,
) -> Result<operations::Report, Box<dyn std::error::Error>> {
    let selected = request
        .settings
        .selection
        .as_ref()
        .ok_or("需要重新选择成员")?;
    let output = request.settings.output.as_deref().ok_or("需要输出位置")?;
    let policy = load_policy(request)?;
    let db = open_database(&policy, false)?;
    let services = policy.services(db.as_ref().map(smartzip_db::SmartZipDb::connection));
    let candidates = selection_candidates(request, &services.passwords)?;
    let (plan, report) = selected
        .binding
        .execute(
            request.settings.approval.as_ref(),
            output,
            request.settings.plan.clone().unwrap_or_default(),
            &services.passwords,
            &candidates,
            policy.values().limits.max_output_bytes,
            cancel,
        )
        .await?;
    let mut result = operations::Report::default();
    result.lines.push(format!(
        "已提取 {} 项 · 复用 {} 项 · 失败 {} 项",
        report.written.len(),
        report.reused.len(),
        report.failures.len()
    ));
    if !report.written.is_empty() || !report.reused.is_empty() {
        result.outputs.push(plan.output.clone());
        for path in report.renamed {
            result
                .lines
                .push(format!("已改名保存到 {}", path.display()));
        }
    }
    if report.structural_error {
        result.failures += 1;
        result
            .lines
            .push("归档结构异常，未确认的内容没有写入目标。".into());
    }
    for (index, reason) in report.failures {
        result.failures += 1;
        let source = plan
            .paths
            .iter()
            .find(|r| r.index == index)
            .map(|r| r.source.display().to_string())
            .unwrap_or_else(|| index.to_string());
        result.lines.push(format!(
            "{source} · {}",
            category_label(reason.category).unwrap_or(&reason.message)
        ));
    }
    Ok(result)
}
