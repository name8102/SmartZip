//! Read-only plans may be queued, but only the staged preview owns saved bytes.
//! The approval itself is never serialized or reconstructed from a displayed row.
use super::*;
use smartzip_archive::session::{ArchiveSession, OpenOptions};
use smartzip_passwords::{PasswordCandidate, PasswordService};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub struct Preview(PreviewKind);
enum PreviewKind {
    Roots(Vec<Arc<ExtractionPlan>>),
    Selection(Arc<ArchiveSession>, SessionPlan),
    Exact(Box<ExactPreview>),
}

pub enum Submission {
    Run(Approval),
    Published(PathBuf),
}

#[derive(Clone)]
pub struct Approval(Arc<Grant>);
enum Grant {
    Roots(BTreeMap<String, Arc<ExtractionPlan>>),
    Selection(Arc<ArchiveSession>, SessionPlan),
}
impl PartialEq for Approval {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Approval {}

impl Preview {
    pub fn plans(&self) -> &[Arc<ExtractionPlan>] {
        match &self.0 {
            PreviewKind::Roots(plans) => plans,
            PreviewKind::Selection(_, plan) => std::slice::from_ref(plan.plan()),
            PreviewKind::Exact(exact) => std::slice::from_ref(exact.plan()),
        }
    }
    pub fn staged_archives(&self) -> Option<usize> {
        match &self.0 {
            PreviewKind::Exact(exact) => Some(exact.archives()),
            _ => None,
        }
    }
    pub fn confirm(
        self,
        options: &PlanOptions,
        output: &Path,
        cancel: &CancellationToken,
    ) -> Result<Submission> {
        if cancel.is_cancelled() {
            return Err(SmartZipError::Cancelled);
        }
        let grant = match self.0 {
            PreviewKind::Exact(exact) => {
                return exact
                    .publish(options, output, cancel)
                    .map(Submission::Published)
            }
            PreviewKind::Selection(session, plan) => Grant::Selection(session, plan),
            PreviewKind::Roots(plans) => {
                let mut roots = BTreeMap::new();
                for plan in plans {
                    let catalog = plan.catalog_id.clone().ok_or(SmartZipError::StaleCatalog)?;
                    roots.insert(catalog, plan);
                }
                Grant::Roots(roots)
            }
        };
        Ok(Submission::Run(Approval(Arc::new(grant))))
    }
}

impl SmartZipEngine {
    pub async fn preview(
        &self,
        backend: &dyn smartzip_archive::ArchiveExecutor,
        request: ExtractWorkflowRequest,
        interaction: crate::ExtractInteraction<'_>,
        exact: bool,
    ) -> Result<Preview> {
        let policy = self
            .run_policy
            .as_deref()
            .ok_or_else(|| invalid("missing preview policy"))?;
        if exact {
            if self.explicit_volumes.is_some()
                || self.payload.is_some()
                || self.catalog_id.is_some()
            {
                return Err(invalid("精确预览需要单个完整归档"));
            }
            let staged = ExactPreview::prepare(
                backend,
                policy,
                request,
                self.plan_options.clone(),
                self.cancellation.clone(),
            )
            .await?;
            return Ok(Preview(PreviewKind::Exact(Box::new(staged))));
        }
        let plans = self
            .plan_extraction(
                backend,
                &policy.services(None).passwords,
                request,
                interaction,
                None,
            )
            .await?;
        Ok(Preview(PreviewKind::Roots(
            plans.into_iter().map(Arc::new).collect(),
        )))
    }

    pub fn with_draft(mut self, options: PlanOptions, approval: Option<Approval>) -> Self {
        self.plan_options = if approval.is_some() {
            options
        } else {
            options.unapproved()
        };
        self.approved_roots = approval;
        self
    }
}

impl Approval {
    pub(crate) fn root(&self, id: Option<&str>) -> Result<&ExtractionPlan> {
        let Grant::Roots(roots) = &*self.0 else {
            return Err(SmartZipError::StaleCatalog);
        };
        id.and_then(|id| roots.get(id))
            .map(AsRef::as_ref)
            .ok_or(SmartZipError::StaleCatalog)
    }
}

impl ExtractionPlan {
    /// A fresh collision may allocate an alternate name, never a new overwrite.
    pub(crate) fn check_approval(&self, displayed: &Self) -> Result<()> {
        if self.base != displayed.base
            || self.options != displayed.options
            || self.paths.len() != displayed.paths.len()
        {
            return Err(invalid("selection or output changed; preview again"));
        }
        for (now, old) in self.paths.iter().zip(&displayed.paths) {
            if now.index != old.index || now.source != old.source {
                return Err(SmartZipError::StaleCatalog);
            }
            if (old.action == PlanAction::Overwrite
                || now.action == PlanAction::Overwrite && old.action != PlanAction::Ask)
                && (old.action != now.action
                    || old.target != now.target
                    || self.overwrite_versions.get(&now.index)
                        != displayed.overwrite_versions.get(&old.index))
            {
                return Err(invalid("overwrite target changed; preview again"));
            }
        }
        Ok(())
    }
}

/// A restored job retains the catalog identity, not its decoder or passwords.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBinding {
    input: smartzip_core::ArchiveInput,
    catalog: String,
    rules: smartzip_core::NameRules,
    pub temporary_source: bool,
}

impl SessionBinding {
    pub fn new(session: &ArchiveSession, temporary_source: bool) -> Self {
        Self {
            input: session.input().clone(),
            catalog: session.catalog_id().into(),
            rules: session.name_rules(),
            temporary_source,
        }
    }

    async fn reopen(
        &self,
        candidates: &[PasswordCandidate],
        limit: u64,
        cancel: CancellationToken,
    ) -> Result<Arc<ArchiveSession>> {
        if self.temporary_source {
            return Err(invalid("嵌套归档已关闭，请从外层归档重新打开。"));
        }
        let mut options = OpenOptions::new(self.input.clone());
        options.encoding = smartzip_core::EncodingMode::PerMember(self.rules.clone());
        if limit != 0 {
            options.byte_limit = limit;
        }
        let mut keys = candidates.iter().filter(|key| !key.value.is_empty());
        loop {
            match ArchiveSession::open(options.clone(), cancel.clone()).await {
                Ok(session) => return Ok(Arc::new(session)),
                Err(
                    e @ (SmartZipError::PasswordRequired { .. }
                    | SmartZipError::WrongPassword { .. }
                    | SmartZipError::PasswordIndeterminate { .. }),
                ) => {
                    options.password = Some(keys.next().ok_or(e)?.value.clone());
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn preview(
        &self,
        live: Option<Arc<ArchiveSession>>,
        output: &Path,
        options: PlanOptions,
        candidates: &[PasswordCandidate],
        limit: u64,
        cancel: CancellationToken,
    ) -> Result<Preview> {
        let session = match live {
            Some(session) => session,
            None => self.reopen(candidates, limit, cancel).await?,
        };
        if session.catalog_id() != self.catalog {
            return Err(SmartZipError::StaleCatalog);
        }
        let plan = SessionPlan::for_session(&session, output, options)?;
        Ok(Preview(PreviewKind::Selection(session, plan)))
    }

    pub async fn execute(
        &self,
        approval: Option<&Approval>,
        output: &Path,
        options: PlanOptions,
        passwords: &PasswordService<'_>,
        candidates: &[PasswordCandidate],
        limit: u64,
        cancel: CancellationToken,
    ) -> Result<(SessionPlan, PlanReport)> {
        let (session, plan) = match approval.map(|a| &*a.0) {
            Some(Grant::Selection(session, plan)) if session.catalog_id() == self.catalog => {
                if plan.options != options
                    || plan.base
                        != if options.destination == DestinationIntent::Beside {
                            options.base_for(&session.input().path, output)?
                        } else {
                            destination(output)?
                        }
                {
                    return Err(invalid("selection or output changed; preview again"));
                }
                (session.clone(), plan.clone())
            }
            Some(_) => return Err(SmartZipError::StaleCatalog),
            None => {
                let session = self.reopen(candidates, limit, cancel.clone()).await?;
                if session.catalog_id() != self.catalog {
                    return Err(SmartZipError::StaleCatalog);
                }
                let plan = SessionPlan::for_session(&session, output, options.unapproved())?;
                (session, plan)
            }
        };
        let report = plan
            .execute_with_passwords(
                &session,
                candidates,
                |key| {
                    let _ = passwords.record_success(key);
                },
                cancel,
            )
            .await?;
        Ok((plan, report))
    }
}
