//! A path preview consumes exactly the inputs of execution. Only the binding
//! (not the live decoder, staged bytes, output approvals or password) is durable.
use super::*;
use crate::archive_browser::ArchiveView;
use serde::{Deserialize, Serialize};
use smartzip_archive::session::{ArchiveSession, OpenOptions};
use smartzip_engine::planning::{ExtractionPlan, PlanOptions};
use smartzip_passwords::{PasswordCandidate, PasswordCandidateRequest, PasswordService};

pub(crate) struct OpenSelection {
    pub session: Arc<ArchiveSession>,
    pub plan: Option<Arc<ExtractionPlan>>,
    // Keep a nested source alive even if its tab is closed.
    guard: Option<Arc<ArchiveView>>,
}
impl PartialEq for OpenSelection {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for OpenSelection {}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Selection {
    pub input: smartzip_core::ArchiveInput,
    pub catalog: String,
    pub rules: smartzip_core::NameRules,
    pub temporary_source: bool,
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
            input: session.input().clone(),
            catalog: session.catalog_id().into(),
            rules: session.name_rules(),
            temporary_source,
            live: Some(Arc::new(OpenSelection {
                session,
                guard: Some(guard),
                plan: None,
            })),
        }
    }
    pub fn reset_approval(&mut self) {
        if let Some(s) = &self.live {
            self.live = Some(Arc::new(OpenSelection {
                session: s.session.clone(),
                guard: s.guard.clone(),
                plan: None,
            }));
        }
    }
    pub fn attach(&mut self, preview: &Preview) {
        if let (Some(session), [plan]) = (&preview.opened, preview.plans.as_slice()) {
            self.live = Some(Arc::new(OpenSelection {
                session: session.clone(),
                guard: self.live.as_ref().and_then(|s| s.guard.clone()),
                plan: Some(plan.clone()),
            }));
        }
    }
    async fn reopen(
        &self,
        req: &JobRequest,
        candidates: &[PasswordCandidate],
        cancel: CancellationToken,
    ) -> Result<Arc<ArchiveSession>, String> {
        if let Some(live) = &self.live {
            return Ok(live.session.clone());
        }
        if self.temporary_source {
            return Err("嵌套归档已关闭，请从外层归档重新打开。".into());
        }
        let mut options = OpenOptions::new(self.input.clone());
        options.encoding = smartzip_core::EncodingMode::PerMember(self.rules.clone());
        let limit = req
            .resolved
            .as_ref()
            .map_or(0, |r| r.values.limits.max_output_bytes);
        if limit != 0 {
            options.byte_limit = limit;
        }
        // A restored task has no live decoder. Only a protected catalog
        // needs a password here; member passwords are resolved at execution.
        let mut keys = candidates.iter().filter(|key| !key.value.is_empty());
        let session = loop {
            match ArchiveSession::open(options.clone(), cancel.clone()).await {
                Ok(session) => break session,
                Err(e) => {
                    if matches!(
                        e,
                        smartzip_core::SmartZipError::PasswordRequired { .. }
                            | smartzip_core::SmartZipError::WrongPassword { .. }
                            | smartzip_core::SmartZipError::PasswordIndeterminate { .. }
                    ) {
                        if let Some(key) = keys.next() {
                            options.password = Some(key.value.clone());
                            continue;
                        }
                    }
                    return Err(e.to_string());
                }
            }
        };
        if session.catalog_id() != self.catalog {
            return Err("源归档已更换，请重新打开并选择要提取的内容。".into());
        }
        Ok(Arc::new(session))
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
    policy: &CompiledRunPolicy,
) -> std::io::Result<smartzip_engine::ExtractWorkflowRequest> {
    let c = policy.values();
    let inputs = req
        .paths
        .iter()
        .map(std::path::absolute)
        .collect::<std::io::Result<Vec<_>>>()?;
    let output_dir = match &req.settings.output {
        Some(path) => std::path::absolute(path)?,
        None => inputs
            .first()
            .and_then(|p| p.parent())
            .ok_or_else(|| std::io::Error::other("没有可用的输入目录"))?
            .to_path_buf(),
    };
    let encoding_mode = if ["auto", "backend"].contains(&c.extraction.encoding.mode.as_str()) {
        smartzip_core::EncodingMode::Auto
    } else {
        smartzip_core::EncodingMode::Override(c.extraction.encoding.mode.clone())
    };
    Ok(smartzip_engine::ExtractWorkflowRequest {
        inputs,
        output_dir,
        recursion_limit: c.extraction.recursion.max_depth,
        encoding_mode,
        scanner: Default::default(),
        password_candidates: smartzip_passwords::PasswordCandidateRequest {
            manual: req.settings.passwords.clone(),
            include_empty: true,
        },
        layout_policy: smartzip_engine::layout::OutputLayoutPolicy::Conservative,
        single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::Auto,
        embedded_scan_mode: smartzip_core::EmbeddedScanMode::Auto,
        force: req.settings.force,
        limits: c.limits.clone(),
    })
}
pub(super) fn configured(
    mut engine: SmartZipEngine,
    request: &JobRequest,
) -> std::io::Result<SmartZipEngine> {
    if !request.settings.tools.volumes.is_empty() {
        let mut paths = vec![request.paths[0].clone()];
        paths.extend_from_slice(&request.settings.tools.volumes);
        engine = engine
            .with_explicit_volumes(smartzip_engine::volumes::ExplicitVolumes::ordered(paths)?);
    }
    if let Some(plan) = &request.settings.plan {
        engine = engine.with_plan_options(plan.clone());
    }
    Ok(engine)
}

pub(crate) struct Preview {
    pub exact: Option<smartzip_engine::planning::ExactPreview>,
    pub plans: Vec<Arc<ExtractionPlan>>,
    pub opened: Option<Arc<ArchiveSession>>,
}

/// Preview only reads the provided files and the filesystem. In particular it
/// cannot record a successful password or a history entry.
pub(crate) fn preview(request: &JobRequest, cancel: CancellationToken) -> Result<Preview, String> {
    let rt = io_runtime()?;
    let result: Result<_, Box<dyn std::error::Error>> = rt.block_on(async {
        let target = request
            .settings
            .output
            .as_deref()
            .ok_or("请先选择输出目录")?;
        if let Some(selection) = &request.settings.selection {
            let candidates = if selection.live.is_some() {
                Vec::new()
            } else {
                let policy = load_policy(request)?;
                let db = open_database(&policy, true)?;
                let services =
                    policy.services(db.as_ref().map(smartzip_db::SmartZipDb::connection));
                selection_candidates(request, &services.passwords)?
            };
            let session = selection
                .reopen(request, &candidates, cancel.clone())
                .await?;
            let plan = ExtractionPlan::for_session(
                &session,
                target,
                request.settings.plan.clone().unwrap_or_default(),
            )?;
            return Ok(Preview {
                exact: None,
                plans: vec![Arc::new(plan)],
                opened: Some(session),
            });
        }
        let policy = load_policy(request)?;
        let services = policy.services(None);
        let backend = smartzip_archive::BackendRouter::from_config(&policy.values().backends)?;
        let args = extraction_request(request, &policy)?;
        let engine = configured(
            SmartZipEngine::default()
                .with_run_policy(policy.clone())
                .with_cancellation_token(cancel),
            request,
        )?;
        let plans = engine
            .plan_extraction(
                &backend,
                &services.passwords,
                args,
                Default::default(),
                None,
            )
            .await?;
        Ok(Preview {
            exact: None,
            plans: plans.into_iter().map(Arc::new).collect(),
            opened: None,
        })
    });
    result.map_err(|e| e.to_string())
}

/// Explicit action only. The staged tree never enters a durable job.
pub(crate) fn preview_exact(
    request: &JobRequest,
    cancel: CancellationToken,
) -> Result<Preview, String> {
    let result = || -> Result<_, Box<dyn std::error::Error>> {
        if request.operation != TaskOperation::Extract
            || request.settings.selection.is_some()
            || !request.settings.tools.volumes.is_empty()
            || request.settings.output.is_none()
        {
            return Err("请选择单个完整归档和已有的输出目录".into());
        }
        let policy = load_policy(request)?;
        let backend = smartzip_archive::BackendRouter::from_config(&policy.values().backends)?;
        let exact = io_runtime()?.block_on(smartzip_engine::planning::ExactPreview::prepare(
            &backend,
            &policy,
            extraction_request(request, &policy)?,
            request.settings.plan.clone().unwrap_or_default(),
            cancel,
        ))?;
        Ok(Preview {
            plans: vec![exact.plan().clone()],
            opened: None,
            exact: Some(exact),
        })
    };
    result().map_err(|e| e.to_string())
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
    let session = selected
        .reopen(request, &candidates, cancel.clone())
        .await?;
    let plan = if let Some(plan) = selected.live.as_ref().and_then(|s| s.plan.clone()) {
        plan
    } else {
        let mut opts = request
            .settings
            .plan
            .clone()
            .unwrap_or_else(PlanOptions::default);
        // An overwrite approval never survives process death.
        if opts.conflict == Some(smartzip_config::Conflict::Overwrite) {
            opts.conflict = Some(smartzip_config::Conflict::Ask);
        }
        Arc::new(ExtractionPlan::for_session(&session, output, opts)?)
    };
    let report = plan
        .execute_with_passwords(
            &session,
            &candidates,
            |key| {
                let _ = services.passwords.record_success(key);
            },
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
