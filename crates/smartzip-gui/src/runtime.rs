//! Archive workers own their runtime and database; only messages cross the UI boundary.
use async_trait::async_trait;
use smartzip_core::{TaskEvent, TaskEventKind};
use smartzip_engine::{
    CompiledRunPolicy, EmbeddedSelectionChoice, EncodingConfirmationChoice,
    EncodingConfirmationContext, InteractiveEmbeddedPrompter, InteractiveEncodingPrompter,
    InteractiveOutputPrompter, InteractivePasswordPrompter, OutputCollisionStrategy,
    SmartZipEngine,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TaskOperation {
    Extract,
    Detect,
    List,
    Test,
}
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TaskSettings {
    pub queued_task_id: Option<String>,
    pub force: bool,
    pub output: Option<PathBuf>,
    pub recursive: Option<bool>,
    pub smart_layout: Option<bool>,
    pub auto_encoding: Option<bool>,
    pub delete_source: bool,
    #[serde(skip)]
    pub passwords: Vec<String>,
    pub temporary_passwords: bool,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct JobRequest {
    pub operation: TaskOperation,
    pub paths: Vec<PathBuf>,
    pub settings: TaskSettings,
    pub resolved: Option<smartzip_config::ResolvedConfig>,
}
pub enum InteractionRequest {
    Duplicate {
        duplicate: smartzip_engine::DuplicateArchive,
        respond: oneshot::Sender<smartzip_engine::DuplicateChoice>,
    },
    Password {
        path: PathBuf,
        remember: bool,
        respond: oneshot::Sender<Option<String>>,
    },
    Output {
        path: PathBuf,
        output: PathBuf,
        respond: oneshot::Sender<OutputCollisionStrategy>,
    },
    Embedded {
        path: PathBuf,
        decision: smartzip_core::DetectionDecision,
        respond: oneshot::Sender<EmbeddedSelectionChoice>,
    },
    Encoding {
        path: PathBuf,
        context: EncodingConfirmationContext,
        respond: oneshot::Sender<EncodingConfirmationChoice>,
    },
}
impl InteractionRequest {
    pub fn is_closed(&self) -> bool {
        match self {
            Self::Duplicate { respond, .. } => respond.is_closed(),
            Self::Password { respond, .. } => respond.is_closed(),
            Self::Output { respond, .. } => respond.is_closed(),
            Self::Embedded { respond, .. } => respond.is_closed(),
            Self::Encoding { respond, .. } => respond.is_closed(),
        }
    }
}

pub struct JobOutcome {
    pub status: String,
    pub detail: JobDetail,
    pub warnings: Vec<String>,
}
#[derive(Debug, Default)]
pub(crate) enum JobDetail {
    #[default]
    None,
    Archive(Arc<crate::archive_browser::ArchiveView>),
    Extract(Box<smartzip_engine::ExtractWorkflowResult>),
    Detect(Box<smartzip_engine::FileAwareDetectResult>),
    Test(Box<smartzip_engine::TestWorkflowResult>),
}

impl JobDetail {
    pub(crate) fn report(&self) -> Vec<String> {
        match self {
            Self::Detect(result) => {
                let mut lines = vec![format!("检测到 {} 个内嵌归档候选", result.embedded_count)];
                lines.extend(result.reason.iter().cloned());
                lines
            }
            Self::Test(result) => integrity_report(&result.files),
            Self::Extract(result) => result
                .duplicates
                .iter()
                .map(|duplicate| {
                    format!(
                        "{} · {} · 上次成功：{} · 输出：{}",
                        if duplicate.pending {
                            "待决定"
                        } else {
                            "历史跳过"
                        },
                        duplicate.path.display(),
                        duplicate.last_success_at,
                        duplicate
                            .output
                            .as_deref()
                            .map_or_else(|| "未知".into(), |path| path.display().to_string())
                    )
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn has_diagnostics(&self) -> bool {
        matches!(self, Self::Extract(_) | Self::Detect(_) | Self::Test(_))
    }

    pub(crate) fn diagnostics(&self) -> Option<serde_json::Result<String>> {
        Some(match self {
            Self::Extract(result) => serde_json::to_string_pretty(result),
            Self::Detect(result) => serde_json::to_string_pretty(result),
            Self::Test(result) => serde_json::to_string_pretty(result),
            _ => return None,
        })
    }
}

fn status_from_exit_code(code: i32) -> String {
    match code {
        0 => "completed",
        2 => "partial",
        130 => "cancelled",
        3 => "pending_decision",
        _ => "failed",
    }
    .into()
}

fn integrity_report(files: &[smartzip_archive::integrity::TestArchiveReport]) -> Vec<String> {
    use smartzip_archive::integrity::{Coverage, Integrity};
    let mut lines = Vec::new();
    for file in files {
        let integrity = match file.integrity {
            Integrity::Intact => "完好",
            Integrity::Corrupt => "确认损坏",
            Integrity::Incomplete => "缺少分卷",
            Integrity::Unknown => "尚不能确定",
        };
        let coverage = match file.coverage {
            Coverage::Complete => "完整",
            Coverage::Partial => "部分",
            Coverage::None => "未检查",
        };
        lines.push(format!("完整性：{integrity} · 检查范围：{coverage}"));
        for (count, label) in [
            (file.confirmed_volumes.len(), "确认损坏的卷"),
            (file.suspect_groups.len(), "疑似损坏的分卷组"),
            (file.missing_volumes.len(), "缺失卷"),
            (file.unreadable_volumes.len(), "无法读取的卷"),
            (file.unchecked_volumes.len(), "未检查的卷"),
        ] {
            if count > 0 {
                lines.push(format!("{label}：{count}"));
            }
        }
        lines.extend(file.stop_reasons.iter().cloned());
    }
    lines
}

pub enum JobMessage {
    Event(TaskEvent),
    Prompt(InteractionRequest),
    Finished(JobOutcome),
    Failed(String),
}
#[derive(Clone, Default)]
struct Mailbox(Arc<Mutex<VecDeque<JobMessage>>>);
impl Mailbox {
    fn push(&self, message: JobMessage) {
        let mut queue = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Only adjacent progress events are interchangeable; preserve route and phase ordering.
        if let JobMessage::Event(event) = &message {
            if matches!(event.kind, TaskEventKind::Progress(_)) {
                if let Some(JobMessage::Event(last)) = queue.back_mut() {
                    if last.task_id == event.task_id
                        && matches!(last.kind, TaskEventKind::Progress(_))
                    {
                        *last = event.clone();
                        return;
                    }
                }
            }
        }
        // One worker can have only one outstanding prompt and one terminal
        // message. Bound diagnostic backlog without dropping either control message.
        const MAX_PENDING_EVENTS: usize = 2048;
        if queue.len() >= MAX_PENDING_EVENTS {
            if let Some(index) = queue
                .iter()
                .position(|item| matches!(item, JobMessage::Event(_)))
            {
                queue.remove(index);
            }
        }
        queue.push_back(message);
    }
    fn drain(&self) -> Vec<JobMessage> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }
}
pub struct JobHandle {
    pub roots: Arc<smartzip_engine::task_manager::TaskManager>,
    mailbox: Mailbox,
    cancellation: CancellationToken,
    root_revision: u64,
}
impl JobHandle {
    pub fn snapshot_if_changed(
        &mut self,
    ) -> Option<Vec<smartzip_engine::task_manager::FileTaskSnapshot>> {
        let revision = self.roots.revision();
        if self.root_revision == revision {
            return None;
        }
        self.root_revision = revision;
        Some(self.roots.snapshot())
    }
    pub fn drain(&self) -> Vec<JobMessage> {
        self.mailbox.drain()
    }
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }
}
impl Drop for JobHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn spawn_job_at(request: JobRequest, queue_position: i64) -> Result<JobHandle, String> {
    if request.paths.is_empty() {
        return Err("请先添加文件".into());
    }
    if matches!(
        request.operation,
        TaskOperation::Detect | TaskOperation::List
    ) && request.paths.len() != 1
    {
        return Err("检测和预览任务每次需要一个文件".into());
    }
    let mailbox = Mailbox::default();
    let cancellation = CancellationToken::new();
    let roots = Arc::new(smartzip_engine::task_manager::TaskManager::default());
    let worker_roots = roots.clone();
    let worker_mailbox = mailbox.clone();
    let worker_token = cancellation.clone();
    std::thread::Builder::new()
        .name("smartzip-archive".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                runtime.block_on(run_job(
                    request,
                    queue_position,
                    worker_mailbox.clone(),
                    worker_token.clone(),
                    worker_roots.clone(),
                ))
            }));
            let message = match result {
                Ok(Ok(outcome)) => JobMessage::Finished(outcome),
                Ok(Err(_)) if worker_token.is_cancelled() => JobMessage::Finished(JobOutcome {
                    status: "cancelled".into(),
                    detail: JobDetail::None,
                    warnings: vec![],
                }),
                Ok(Err(error)) => JobMessage::Failed(error),
                Err(_) => JobMessage::Failed("归档工作线程异常终止".into()),
            };
            worker_mailbox.push(message);
        })
        .map_err(|e| e.to_string())?;
    Ok(JobHandle {
        roots,
        mailbox,
        cancellation,
        root_revision: 0,
    })
}

#[derive(Clone)]
struct Prompter {
    remember_at: Option<PathBuf>,
    mailbox: Mailbox,
    cancellation: CancellationToken,
    gate: Arc<tokio::sync::Mutex<()>>,
}
impl Prompter {
    async fn receive<T>(&self, receiver: oneshot::Receiver<T>, fallback: T) -> T {
        tokio::select! { biased; _ = self.cancellation.cancelled() => fallback, result = receiver => result.unwrap_or(fallback) }
    }
}
#[async_trait]
impl InteractivePasswordPrompter for Prompter {
    async fn prompt(&self, path: &Path) -> Option<String> {
        let _guard = self.gate.lock().await;
        let (respond, receiver) = oneshot::channel();
        self.mailbox
            .push(JobMessage::Prompt(InteractionRequest::Password {
                path: path.into(),
                respond,
                remember: self.remember_at.is_some(),
            }));
        let value = self.receive(receiver, None).await?;
        if let Some(db_path) = self
            .remember_at
            .as_ref()
            .filter(|_| !value.is_empty())
            .cloned()
        {
            let candidate = value.clone();
            // Archive success is recorded separately, only after verification.
            // A busy/unavailable library must not prevent a manual attempt.
            let _ = tokio::task::spawn_blocking(move || -> smartzip_db::Result<()> {
                let db = smartzip_db::SmartZipDb::open(db_path)?;
                let repo = smartzip_db::password::PasswordRepository::new(db.connection());
                if repo.get_by_value(&candidate)?.is_none() {
                    repo.upsert(smartzip_db::password::NewPassword {
                        value: &candidate,
                        source: "manual",
                        pinned: false,
                    })?;
                }
                Ok(())
            })
            .await;
        }
        Some(value)
    }
}
#[async_trait]
impl InteractiveOutputPrompter for Prompter {
    async fn prompt(&self, path: PathBuf, output: PathBuf) -> OutputCollisionStrategy {
        let _guard = self.gate.lock().await;
        let (respond, receiver) = oneshot::channel();
        self.mailbox
            .push(JobMessage::Prompt(InteractionRequest::Output {
                path,
                output,
                respond,
            }));
        self.receive(receiver, OutputCollisionStrategy::Skip).await
    }
}
#[async_trait]
impl InteractiveEmbeddedPrompter for Prompter {
    async fn prompt(
        &self,
        path: &Path,
        decision: &smartzip_core::DetectionDecision,
    ) -> EmbeddedSelectionChoice {
        let _guard = self.gate.lock().await;
        let (respond, receiver) = oneshot::channel();
        self.mailbox
            .push(JobMessage::Prompt(InteractionRequest::Embedded {
                path: path.into(),
                decision: decision.clone(),
                respond,
            }));
        self.receive(receiver, EmbeddedSelectionChoice::Skip).await
    }
}
#[async_trait]
impl InteractiveEncodingPrompter for Prompter {
    async fn prompt(
        &self,
        path: &Path,
        context: &EncodingConfirmationContext,
    ) -> EncodingConfirmationChoice {
        let _guard = self.gate.lock().await;
        let (respond, receiver) = oneshot::channel();
        self.mailbox
            .push(JobMessage::Prompt(InteractionRequest::Encoding {
                path: path.into(),
                context: context.clone(),
                respond,
            }));
        self.receive(receiver, EncodingConfirmationChoice::SkipArchive)
            .await
    }
}

fn load_policy(request: &JobRequest) -> Result<CompiledRunPolicy, Box<dyn std::error::Error>> {
    let mut resolved = if let Some(resolved) = &request.resolved {
        resolved.clone()
    } else {
        let paths = smartzip_platform::PlatformPaths::try_new()?;
        let environment = std::env::var_os("SMARTZIP_CONFIG").map(PathBuf::from);
        let selected = smartzip_config::selected_config(
            None,
            false,
            environment.as_deref(),
            &paths.config_path(),
        )?;
        smartzip_config::ResolvedConfig::load(selected.as_deref())?
    };
    let mut patches = Vec::new();
    if let Some(value) = request.settings.recursive {
        patches.push((
            "extraction.recursion.enabled".into(),
            toml::Value::Boolean(value),
        ));
    }
    if let Some(value) = request.settings.smart_layout {
        patches.push((
            "extraction.output.layout".into(),
            toml::Value::String(if value { "smart" } else { "conservative" }.into()),
        ));
    }
    if let Some(value) = request.settings.auto_encoding {
        patches.push((
            "extraction.encoding.mode".into(),
            toml::Value::String(if value { "auto" } else { "backend" }.into()),
        ));
    }
    if let Some(output) = &request.settings.output {
        patches.push((
            "extraction.output.destination".into(),
            toml::Value::String("directory".into()),
        ));
        patches.push((
            "extraction.output.directory".into(),
            toml::Value::String(std::path::absolute(output)?.to_string_lossy().into_owned()),
        ));
    }
    resolved.apply(&patches)?;
    if request.settings.temporary_passwords {
        resolved.apply(&[
            ("passwords.save_success".into(), toml::Value::Boolean(false)),
            (
                "passwords.record_statistics".into(),
                toml::Value::Boolean(false),
            ),
        ])?;
        for key in ["passwords.save_success", "passwords.record_statistics"] {
            resolved
                .origins
                .insert(key.into(), "task:temporary-password".into());
        }
        if let Some(position) = resolved
            .values
            .passwords
            .sources
            .iter()
            .position(|source| *source == smartzip_config::PasswordSource::Manual)
        {
            resolved.values.passwords.sources.remove(position);
        }
        resolved
            .values
            .passwords
            .sources
            .insert(0, smartzip_config::PasswordSource::Manual);
        resolved
            .origins
            .insert("passwords.sources".into(), "task:temporary-password".into());
    }
    if !request.settings.passwords.is_empty()
        && resolved.values.passwords.mode == smartzip_config::PasswordMode::Off
    {
        return Err("密码功能已在配置中关闭".into());
    }
    Ok(CompiledRunPolicy::compile(resolved)?)
}
fn open_database(
    policy: &CompiledRunPolicy,
) -> Result<Option<smartzip_db::SmartZipDb>, Box<dyn std::error::Error>> {
    if !policy.needs_database() {
        return Ok(None);
    }
    let path = match &policy.values().state.database {
        Some(path) => path.clone(),
        None => smartzip_platform::PlatformPaths::try_new()?.db_path(),
    };
    let db = if policy.values().state.mode == smartzip_config::StateMode::ReadOnly {
        smartzip_db::SmartZipDb::open_read_only(&path)?
    } else {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        smartzip_db::SmartZipDb::open(&path)?
    };
    Ok(Some(db))
}

async fn run_job(
    request: JobRequest,
    _queue_position: i64,
    mailbox: Mailbox,
    cancellation: CancellationToken,
    roots: Arc<smartzip_engine::task_manager::TaskManager>,
) -> Result<JobOutcome, String> {
    run_job_inner(request, mailbox, cancellation, roots)
        .await
        .map_err(|e| e.to_string())
}
async fn run_job_inner(
    request: JobRequest,
    mailbox: Mailbox,
    cancellation: CancellationToken,
    roots: Arc<smartzip_engine::task_manager::TaskManager>,
) -> Result<JobOutcome, Box<dyn std::error::Error>> {
    use smartzip_engine::history::TaskHistoryRecorder;
    let policy = load_policy(&request)?;
    let c = policy.values();
    let db = open_database(&policy)?;
    let services = policy.services(db.as_ref().map(smartzip_db::SmartZipDb::connection));
    let passwords = &services.passwords;
    let stores = services.stores();
    let recorder = services
        .has_stores()
        .then_some(&stores as &dyn TaskHistoryRecorder);
    let backend = smartzip_archive::BackendRouter::from_config(&c.backends)?;
    let mut warnings = policy.resolved().diagnostics.clone();
    warnings.extend(backend.warnings().iter().cloned());
    let engine = SmartZipEngine::default()
        .with_cancellation_token(cancellation.clone())
        .with_task_manager(roots.clone())
        .with_source_recycling(request.settings.delete_source)
        .with_run_policy(policy.clone());
    let prompts = Prompter {
        remember_at: db
            .as_ref()
            .filter(|_| policy.writes_state() && c.passwords.save_success)
            .and_then(smartzip_db::SmartZipDb::db_path)
            .map(Path::to_owned),
        mailbox: mailbox.clone(),
        cancellation: cancellation.clone(),
        gate: Arc::new(tokio::sync::Mutex::new(())),
    };
    let event_mailbox = mailbox.clone();
    let listener: Option<smartzip_engine::TaskEventListener> =
        Some(Arc::new(move |event: &TaskEvent| {
            event_mailbox.push(JobMessage::Event(event.clone()))
        }));
    let scanner = smartzip_scanner::ScannerConfig::default();
    let encoding = if ["auto", "backend"].contains(&c.extraction.encoding.mode.as_str()) {
        smartzip_core::EncodingMode::Auto
    } else {
        smartzip_core::EncodingMode::Override(c.extraction.encoding.mode.clone())
    };
    let candidates = smartzip_passwords::PasswordCandidateRequest {
        manual: request.settings.passwords.clone(),
        include_empty: true,
    };
    let interactive = c.interaction.mode != smartzip_config::InteractionMode::Never;
    let password_prompt = interactive.then_some(&prompts as &dyn InteractivePasswordPrompter);
    let path = request.paths[0].clone();
    let (status, detail) = match request.operation {
        TaskOperation::Extract => {
            let inputs = request
                .paths
                .iter()
                .map(std::path::absolute)
                .collect::<Result<Vec<_>, _>>()?;
            let output_dir = request
                .settings
                .output
                .clone()
                .map(std::path::absolute)
                .transpose()?
                .unwrap_or_else(|| {
                    inputs[0]
                        .parent()
                        .expect("absolute input path has a parent")
                        .to_path_buf()
                });
            let workflow_request = smartzip_engine::ExtractWorkflowRequest {
                inputs: inputs.clone(),
                output_dir: output_dir.clone(),
                recursion_limit: c.extraction.recursion.max_depth,
                encoding_mode: encoding,
                scanner,
                password_candidates: candidates,
                layout_policy: smartzip_engine::layout::OutputLayoutPolicy::Conservative,
                single_root_name_policy: smartzip_engine::layout::SingleRootNamePolicy::Auto,
                embedded_scan_mode: smartzip_core::EmbeddedScanMode::Auto,
                force: request.settings.force,
                limits: c.limits.clone(),
            };
            let mut prepared =
                smartzip_engine::PreparedExtractTask::new(policy.clone(), workflow_request)?;
            if let Some(id) = &request.settings.queued_task_id {
                prepared = prepared.with_task_id(smartzip_core::TaskId::from_stored(id.clone()));
            }
            let current_work = prepared.run(
                engine,
                &backend,
                db.as_ref().map(smartzip_db::SmartZipDb::connection),
                smartzip_engine::ExtractInteraction {
                    password: Some(&prompts),
                    output: Some(&prompts),
                    embedded: Some(&prompts),
                    encoding: Some(&prompts),
                    duplicate: interactive
                        .then_some(&prompts as &dyn smartzip_engine::InteractiveDuplicatePrompter),
                },
                smartzip_engine::ExtractObserver {
                    listener: listener.clone(),
                    history: None,
                },
            );
            let result = current_work.await?;
            warnings.extend(result.events.iter().filter_map(|event| match &event.kind {
                TaskEventKind::Warning { message } => Some(message.clone()),
                _ => None,
            }));
            (
                status_from_exit_code(i32::from(result.status.exit_code())),
                JobDetail::Extract(Box::new(result)),
            )
        }
        TaskOperation::Detect => {
            let result = engine
                .inspect(
                    &backend,
                    smartzip_engine::InspectRequest { path, scanner },
                    listener,
                    recorder,
                )
                .await?;
            let status = if result.status == "unreadable" {
                "failed"
            } else {
                "completed"
            };
            (status.into(), JobDetail::Detect(Box::new(result)))
        }
        TaskOperation::List => {
            let result = engine
                .list_archive_with_listener_interactive(
                    &backend,
                    passwords,
                    smartzip_engine::ListArchiveRequest {
                        path,
                        scanner,
                        encoding_mode: encoding,
                        password_candidates: candidates,
                    },
                    password_prompt,
                    Some(&prompts),
                    listener,
                    recorder,
                )
                .await?;
            (
                "completed".into(),
                JobDetail::Archive(Arc::new(crate::archive_browser::ArchiveView::new(
                    result, backend,
                ))),
            )
        }
        TaskOperation::Test => {
            let result = engine
                .test_archives(
                    &backend,
                    passwords,
                    smartzip_engine::TestWorkflowRequest {
                        paths: request.paths,
                        encoding,
                        scanner,
                        password_candidates: candidates,
                        diagnose: smartzip_engine::DiagnoseMode::Auto,
                        diagnostic_timeout: None,
                        control: smartzip_archive::diagnostic::DiagnosticControl::with_cancellation(
                            cancellation.clone(),
                        ),
                    },
                    password_prompt,
                    listener,
                    recorder,
                )
                .await?;
            (
                status_from_exit_code(result.exit_code),
                JobDetail::Test(Box::new(result)),
            )
        }
    };
    Ok(JobOutcome {
        status,
        detail,
        warnings,
    })
}

#[cfg(test)]
mod worker_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn progress_coalescing_preserves_route_and_terminal_order() {
        let mailbox = Mailbox::default();
        let task_id = smartzip_core::TaskId::new();
        for value in 0..1000 {
            mailbox.push(JobMessage::Event(TaskEvent {
                task_id: task_id.clone(),
                kind: TaskEventKind::Progress(smartzip_core::TaskProgress::percent(
                    value as f32 / 10.,
                    "extract",
                )),
            }));
        }
        mailbox.push(JobMessage::Event(TaskEvent {
            task_id,
            kind: TaskEventKind::Finished {
                status: "completed".into(),
            },
        }));
        let messages = mailbox.drain();
        assert_eq!(messages.len(), 2);
        assert!(
            matches!(&messages[0], JobMessage::Event(TaskEvent { kind: TaskEventKind::Progress(progress), .. }) if progress.percent == Some(99.9))
        );
        assert!(matches!(
            &messages[1],
            JobMessage::Event(TaskEvent {
                kind: TaskEventKind::Finished { .. },
                ..
            })
        ));
    }
    #[test]
    fn non_progress_backlog_preserves_prompt_and_terminal_delivery() {
        let mailbox = Mailbox::default();
        let (respond, _reply) = oneshot::channel();
        mailbox.push(JobMessage::Prompt(InteractionRequest::Password {
            path: "input.zip".into(),
            remember: false,
            respond,
        }));
        for _ in 0..10_000 {
            mailbox.push(JobMessage::Event(TaskEvent {
                task_id: smartzip_core::TaskId::new(),
                kind: TaskEventKind::PasswordTried { candidate_id: None },
            }));
        }
        mailbox.push(JobMessage::Failed("terminal failure".into()));
        let messages = mailbox.drain();
        assert!(messages.len() <= 2050);
        assert!(matches!(messages.first(), Some(JobMessage::Prompt(_))));
        assert!(matches!(messages.last(), Some(JobMessage::Failed(_))));
    }

    #[tokio::test]
    async fn entered_candidate_is_available_before_it_is_verified() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let prompts = Prompter {
            remember_at: Some(path.clone()),
            mailbox: Mailbox::default(),
            cancellation: CancellationToken::new(),
            gate: Arc::new(tokio::sync::Mutex::new(())),
        };
        let pending = InteractivePasswordPrompter::prompt(&prompts, Path::new("fixture.zip"));
        tokio::pin!(pending);
        tokio::select! {
            _=&mut pending=>panic!("prompt unexpectedly resolved"),
            _=tokio::task::yield_now()=>{}
        }
        let JobMessage::Prompt(InteractionRequest::Password {
            respond,
            remember: true,
            ..
        }) = prompts.mailbox.drain().remove(0)
        else {
            panic!("missing prompt")
        };
        respond.send(Some(" first candidate ".into())).unwrap();
        assert_eq!(pending.await.as_deref(), Some(" first candidate "));
        let db = smartzip_db::SmartZipDb::open(path).unwrap();
        let repo = smartzip_db::password::PasswordRepository::new(db.connection());
        assert_eq!(
            repo.get_by_value(" first candidate ")
                .unwrap()
                .unwrap()
                .success_count,
            0
        );
    }
    #[tokio::test]
    async fn cancellation_releases_unanswered_password_prompt() {
        let prompts = Prompter {
            remember_at: None,
            mailbox: Mailbox::default(),
            cancellation: CancellationToken::new(),
            gate: Arc::new(tokio::sync::Mutex::new(())),
        };
        let token = prompts.cancellation.clone();
        let pending = InteractivePasswordPrompter::prompt(&prompts, Path::new("secret.zip"));
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => panic!("prompt unexpectedly resolved"),
            _ = tokio::task::yield_now() => {}
        }
        let messages = prompts.mailbox.drain();
        assert!(matches!(
            messages.as_slice(),
            [JobMessage::Prompt(InteractionRequest::Password { .. })]
        ));
        token.cancel();
        assert_eq!(pending.await, None);
        // Keep the sender alive through cancellation, so channel closure cannot satisfy this test.
        drop(messages);
    }

    #[tokio::test]
    async fn cloned_prompters_serialize_prompts_and_share_cancellation() {
        let mailbox = Mailbox::default();
        let prompts = Prompter {
            remember_at: None,
            mailbox: mailbox.clone(),
            cancellation: CancellationToken::new(),
            gate: Arc::new(tokio::sync::Mutex::new(())),
        };
        let other = prompts.clone();
        let first = InteractivePasswordPrompter::prompt(&prompts, Path::new("first.zip"));
        tokio::pin!(first);
        tokio::select! {
            _ = &mut first => panic!("first prompt unexpectedly resolved"),
            _ = tokio::task::yield_now() => {}
        }
        let mut first_messages = mailbox.drain();
        let JobMessage::Prompt(InteractionRequest::Password { respond, .. }) =
            first_messages.remove(0)
        else {
            panic!("missing first password prompt");
        };

        let second = InteractivePasswordPrompter::prompt(&other, Path::new("second.zip"));
        tokio::pin!(second);
        tokio::select! {
            _ = &mut second => panic!("second prompt unexpectedly resolved"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(mailbox.drain().is_empty());

        respond.send(Some("secret".into())).unwrap();
        assert_eq!(first.await.as_deref(), Some("secret"));
        tokio::select! {
            _ = &mut second => panic!("second prompt unexpectedly resolved"),
            _ = tokio::task::yield_now() => {}
        }
        let second_messages = mailbox.drain();
        assert!(matches!(
            second_messages.as_slice(),
            [JobMessage::Prompt(InteractionRequest::Password { .. })]
        ));
        prompts.cancellation.cancel();
        assert_eq!(second.await, None);
        drop(second_messages);
    }
    #[test]
    fn quick_settings_override_frozen_configuration() {
        let request = JobRequest {
            operation: TaskOperation::Extract,
            paths: vec!["archive.zip".into()],
            settings: TaskSettings {
                recursive: Some(false),
                auto_encoding: Some(false),
                smart_layout: Some(true),
                ..Default::default()
            },
            resolved: Some(smartzip_config::ResolvedConfig::load(None).unwrap()),
        };
        let policy = load_policy(&request).unwrap();
        assert!(!policy.values().extraction.recursion.enabled);
        assert_eq!(policy.values().extraction.encoding.mode, "backend");
        assert_eq!(
            policy.values().extraction.output.layout,
            smartzip_config::Layout::Smart
        );
    }
    #[test]
    fn temporary_passwords_disable_persistence_without_mutating_snapshot() {
        let mut resolved = smartzip_config::ResolvedConfig::load(None).unwrap();
        resolved.values.passwords.sources = vec![smartzip_config::PasswordSource::Empty];
        let original = resolved.clone();
        let request = JobRequest {
            operation: TaskOperation::Extract,
            paths: vec!["archive.zip".into()],
            settings: TaskSettings {
                passwords: vec!["temporary".into()],
                temporary_passwords: true,
                ..Default::default()
            },
            resolved: Some(resolved),
        };
        let policy = load_policy(&request).unwrap();
        assert!(!policy.values().passwords.save_success);
        assert!(!policy.values().passwords.record_statistics);
        assert_eq!(
            policy.resolved().origins["passwords.save_success"],
            "task:temporary-password"
        );
        assert_eq!(
            policy.resolved().origins["passwords.record_statistics"],
            "task:temporary-password"
        );
        assert_eq!(
            policy.values().passwords.sources[0],
            smartzip_config::PasswordSource::Manual
        );
        assert_eq!(request.resolved.as_ref().unwrap(), &original);
        let mut disabled = request;
        disabled.resolved.as_mut().unwrap().values.passwords.mode =
            smartzip_config::PasswordMode::Off;
        assert!(load_policy(&disabled).is_err());
    }
}

#[async_trait]
impl smartzip_engine::InteractiveDuplicatePrompter for Prompter {
    async fn prompt(
        &self,
        duplicate: &smartzip_engine::DuplicateArchive,
    ) -> smartzip_engine::DuplicateChoice {
        let _guard = self.gate.lock().await;
        let (respond, receiver) = oneshot::channel();
        self.mailbox
            .push(JobMessage::Prompt(InteractionRequest::Duplicate {
                duplicate: duplicate.clone(),
                respond,
            }));
        self.receive(receiver, smartzip_engine::DuplicateChoice::Skip)
            .await
    }
}
