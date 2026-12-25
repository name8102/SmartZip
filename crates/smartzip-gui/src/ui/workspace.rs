//! Application lifetime, worker messages and persisted workspace data.
use super::*;

#[derive(Clone, Copy)]
pub(super) enum DesktopWindow {
    Closed,
    Opening,
    Open(WindowHandle<Root>),
}

pub(super) struct Workspace {
    pub(super) archive_work: std::collections::HashMap<u64, tokio_util::sync::CancellationToken>,
    pub(super) dirty_archives: std::collections::HashSet<u64>,
    pub(super) clipboard: Vec<std::sync::Arc<tempfile::TempDir>>,
    pub(super) queue: Queue,
    pub(super) quick: bool,
    pub(super) transient: bool,
    pub(super) close_at: Option<std::time::Instant>,
    pub(super) requested_plan: Option<planner::Start>,
    pub(super) composer_request: Option<JobRequest>,
    pub(super) composer_paths: Vec<PathBuf>,
    pub(super) queue_store: crate::queue_store::QueueStore,
    pub(super) drafts_loaded: bool,
    pub(super) previews: Queue,
    pub(super) preview_revision: u64,
    pub(super) expanded_preview: Option<u64>,
    pub(super) open_requests: mpsc::Receiver<crate::new_open_request::OpenRequest>,
    pub(super) pending_open: Vec<crate::new_open_request::OpenRequest>,
    pub(super) config: Option<ConfigSnapshot>,
    pub(super) config_revision: u64,
    pub(super) settings: TaskSettings,
    pub(super) message: String,
    pub(super) window: DesktopWindow,
    pub(super) requested_mode: Option<bool>,
    pub(super) quitting: bool,
    pub(super) exit_allow_queue_loss: bool,
    pub(super) inbox: mpsc::Receiver<LibraryMessage>,
    pub(super) sender: mpsc::Sender<LibraryMessage>,
    pub(super) history: Vec<library::HistorySummary>,
    pub(super) history_query: library::HistoryQuery,
    pub(super) password_query: library::Query,
    pub(super) history_version: u64,
    pub(super) password_version: u64,
    pub(super) history_more: bool,
    pub(super) password_count: usize,
    pub(super) history_loading: bool,
    pub(super) password_loading: bool,
    pub(super) history_detail: Option<std::sync::Arc<library::HistoryInspection>>,
    pub(super) history_detail_request: Option<String>,
    pub(super) passwords: Vec<PasswordSummary>,
    pub(super) password_sync: String,
    pub(super) library_busy: bool,
    pub(super) preferences: crate::preferences::Preferences,
    pub(super) preferences_writer: mpsc::Sender<(u64, crate::preferences::Preferences)>,
    pub(super) preferences_revision: u64,
    pub(super) preferences_saved: u64,
    pub(super) exit_prompt_open: bool,
    pub(super) settings_form: Option<Entity<crate::config_form::ConfigForm>>,
    pub(super) settings_form_revision: u64,
    pub(super) requested_page: Option<Page>,
}
pub(super) enum LibraryMessage {
    PreferencesSaved(u64, Result<(), String>),
    Config(Result<Box<ConfigSnapshot>, String>),
    Drafts(Result<Vec<JobRequest>, String>),
    ConfigSaved(Result<Box<ConfigSnapshot>, String>),
    History(u64, Result<library::Page<library::HistorySummary>, String>),
    Passwords(u64, Result<library::PasswordPage, String>),
    TaskDetail(String, Result<library::HistoryInspection, String>),
    Mutation(Result<String, String>),
}
impl Workspace {
    pub(super) fn new(
        open_requests: mpsc::Receiver<crate::new_open_request::OpenRequest>,
        preferences: crate::preferences::Preferences,
        cx: &mut Context<Self>,
    ) -> Self {
        let (sender, inbox) = mpsc::channel();
        let (preferences_writer, preference_rx) =
            mpsc::channel::<(u64, crate::preferences::Preferences)>();
        let preference_reply = sender.clone();
        std::thread::spawn(move || {
            while let Ok(mut update) = preference_rx.recv() {
                while let Ok(next) = preference_rx.try_recv() {
                    update = next;
                }
                let result =
                    crate::preferences::Preferences::path().and_then(|path| update.1.save(&path));
                let _ = preference_reply.send(LibraryMessage::PreferencesSaved(update.0, result));
            }
        });
        let tx = sender.clone();
        std::thread::spawn(move || {
            let _ = tx.send(LibraryMessage::Config(
                library::load_config(&LibraryOptions::default()).map(Box::new),
            ));
        });
        cx.spawn(async move |entity, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if entity
                .update(cx, |state, cx| {
                    let previous: std::collections::HashMap<_, _> =
                        state.queue.jobs.iter().map(|j| (j.id, j.phase)).collect();
                    state.queue_store.sync(&mut state.queue);
                    let limit=match state.preferences.parallel_jobs {
                        0=>std::thread::available_parallelism().map_or(1, |n| (n.get()/4).clamp(1,3)),
                        n=>n,
                    };
                    let mut changed = state.queue.tick_with_limit(limit) | state.previews.tick_with_limit(3);
                    if let Some(error) = &state.queue_store.error {
                        if state.message != *error { state.message = error.clone(); changed = true; }
                    }
                    for job in &state.queue.jobs{
                        if job.phase==Phase::Completed && previous.get(&job.id).is_some_and(|phase|*phase!=job.phase)&& job.request.settings.creation.as_ref().is_some_and(|v|v.reveal){
                            if let Some(path)=job.outputs.first(){cx.reveal_path(path);}
                        }
                    }
                    let attention = state
                        .queue
                        .jobs
                        .iter()
                        .filter(|j| {
                            previous.get(&j.id).is_some_and(|p| *p != j.phase)
                                && matches!(
                                    j.phase,
                                    Phase::Waiting
                                        | Phase::Failed
                                        | Phase::Partial
                                        | Phase::Completed
                                )
                        })
                        .count();
                    if attention > 0 && state.preferences.notifications && !state.quitting {
                        cx.show_system_notification(gpui::SystemNotification {
                            tag: "smartzip-tasks".into(),
                            title: "SmartZip · 任务状态已更新".into(),
                            body: format!("{attention} 项任务已结束或需要处理，打开任务中心查看。")
                                .into(),
                            actions: vec![],
                        });
                    }
                    while let Ok(paths) = state.open_requests.try_recv() {
                        state.pending_open.push(paths);
                    }
                    if state.config.is_some() && state.drafts_loaded && !state.pending_open.is_empty() {
                        for request in std::mem::take(&mut state.pending_open) {
                            let quick=match state.open_request(request) {
                                Ok(quick)=>quick,
                                Err(error)=>{state.message=error;false}
                            };
                            if !quick {state.transient=false;}
                            state.close_at=None;
                            open_view(cx.entity(),quick&&state.quick,cx);
                        }
                        changed = true;
                    }
                    while let Ok(message) = state.inbox.try_recv() {
                        changed = true;
                        if !matches!(
                            message,
                            LibraryMessage::PreferencesSaved(..)
                                | LibraryMessage::Drafts(..)
                                | LibraryMessage::History(..)
                                | LibraryMessage::Passwords(..)
                                | LibraryMessage::TaskDetail(..)
                        ) {
                            state.library_busy = false;
                        }
                        match message {
                            LibraryMessage::PreferencesSaved(revision, result) => {
                                state.preferences_saved = revision;
                                if let Err(error) = result {
                                    state.message = format!("外观偏好保存失败：{error}");
                                }
                            }
                            LibraryMessage::Config(result) => match result {
                                Ok(config) => {
                                    state.message.clear();
                                    if !state.drafts_loaded {
                                        let config = config.resolved.clone();
                                        let tx = state.sender.clone();
                                        std::thread::spawn(move || { let _ = tx.send(LibraryMessage::Drafts(crate::queue_store::load(&config))); });
                                    }
                                    state.config = Some(*config);
                                    state.config_revision += 1;
                                }
                                Err(e) => {
                                    state.config = None;
                                    state.message = e;
                                }
                            },
                            LibraryMessage::Drafts(result) => {
                                state.drafts_loaded = true;
                                match result {
                                    Ok(requests) => {
                                        let count = requests.len();
                                        for request in requests {
                                            if !state.queue.jobs.iter().any(|j| j.request.settings.queued_task_id == request.settings.queued_task_id) { state.queue.restore(request); }
                                        }
                                        if count > 0 { state.message = format!("已恢复 {count} 项等待或中断的任务。可手动继续；临时密码需要重新输入。"); }
                                    }
                                    Err(error) => state.message = error,
                                }
                            }
                            LibraryMessage::ConfigSaved(result) => match result {
                                Ok(config) => {
                                    state.message =
                                        "已保存，新任务将使用这些设置。"
                                            .into();
                                    state.config = Some(*config);
                                    state.config_revision += 1;
                                }
                                Err(e) => state.message = format!("保存失败，修改仍保留：{e}"),
                            },
                            LibraryMessage::History(version, result) => {
                                if version == state.history_version {
                                    state.history_loading = false;
                                    match result {
                                        Ok(page) => {
                                            state.history = page.rows;
                                            state.history_more = page.has_more;
                                            if !state.history.iter().any(|item|Some(&item.id)==state.history_detail_request.as_ref()){
                                                state.history_detail=None;
                                                state.history_detail_request=None;
                                            }
                                        }
                                        Err(e) => state.message = e,
                                    }
                                }
                            }
                            LibraryMessage::Passwords(version, result) => {
                                if version == state.password_version {
                                    state.password_loading = false;
                                    match result {
                                        Ok(page) => {
                                            state.passwords = page.rows;
                                            state.password_count = page.count;
                                            if state.password_query.offset>=page.count&&state.password_query.offset>0{
                                                state.password_query.offset=(page.count.saturating_sub(1)/library::PAGE_SIZE)*library::PAGE_SIZE;
                                                state.reload_passwords();
                                            }
                                            state.password_sync = page.sync;
                                        }
                                        Err(e) => state.message = e,
                                    }
                                }
                            }

                            LibraryMessage::TaskDetail(id, result) => {
                                if state.history_detail_request.as_ref() == Some(&id) {
                                    match result {
                                        Ok(detail) => state.history_detail = Some(std::sync::Arc::new(detail)),
                                        Err(e) => state.message = e,
                                    }
                                }
                            }
                            LibraryMessage::Mutation(result) => {
                                let refresh = result.is_ok();
                                state.message = result.unwrap_or_else(|e| e);
                                if refresh {
                                    state.reload_passwords();
                                }
                            }
                        }
                    }
                    state.queue_store.sync(&mut state.queue);
                    // Only a window launched just for this handoff is transient.
                    // Never close a full workspace, restored queue, or a failed job.
                    if state.transient && state.preferences.quick_close && !state.queue.jobs.is_empty()
                        && state.queue.jobs.iter().all(|j|j.phase==Phase::Completed)
                        && state.previews.jobs.is_empty()&&state.queue_store.settled()
                        && state.message.is_empty() && state.pending_open.is_empty() {
                        if *state.close_at.get_or_insert_with(||std::time::Instant::now()+Duration::from_secs(2))<=std::time::Instant::now(){
                            state.quitting=true;
                        }
                    }else{state.close_at=None;}
                    if state.quitting
                        && !state.queue.has_active()
                        && !state.previews.has_active() && state.archive_work.is_empty()
                        && state.preferences_saved == state.preferences_revision
                        && !state.library_busy
                        && (state.queue_store.settled() || (state.exit_allow_queue_loss && state.queue_store.idle()))
                    {
                        cx.quit();
                    }
                    if changed {
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
        })
        .detach();
        Self {
            queue: Queue::default(),
            quick: false,
            transient: false,
            close_at: None,
            requested_plan: None,
            composer_request: None,
            composer_paths: vec![],
            queue_store: Default::default(),
            drafts_loaded: false,
            previews: Queue::default(),
            preview_revision: 0,
            expanded_preview: None,
            open_requests,
            pending_open: vec![],
            archive_work: Default::default(),
            dirty_archives: Default::default(),
            clipboard: vec![],
            config: None,
            config_revision: 0,
            settings: TaskSettings::default(),
            message: "正在读取配置…".into(),
            window: DesktopWindow::Closed,
            requested_mode: None,
            quitting: false,
            exit_allow_queue_loss: false,
            inbox,
            sender,
            history: vec![],
            history_query: library::HistoryQuery::default(),
            password_query: library::Query::default(),
            history_version: 0,
            password_version: 0,
            history_more: false,
            password_count: 0,
            history_loading: false,
            password_loading: false,
            history_detail: None,
            history_detail_request: None,
            passwords: vec![],
            password_sync: String::new(),
            library_busy: false,
            preferences,
            preferences_writer,
            preferences_revision: 0,
            preferences_saved: 0,
            exit_prompt_open: false,
            settings_form: None,
            settings_form_revision: 0,
            requested_page: None,
        }
    }
    pub(super) fn save_preset(
        &mut self,
        name: String,
        preset: Option<smartzip_config::Preset>,
        replace: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.library_busy {
            return Err("正在保存其他更改，请稍后重试".into());
        }
        if self
            .settings_form
            .as_ref()
            .is_some_and(|f| !f.read(cx).patches(cx).is_empty())
        {
            return Err("请先保存或还原设置页中的修改。".into());
        }
        let cfg = self.config.as_ref().ok_or("配置尚未就绪")?;
        if !smartzip_config::valid_preset_name(&name) {
            return Err("请使用汉字、字母、数字、短横线或下划线作为预设名".into());
        }
        if let Some(p) = &preset {
            p.validate(&name).map_err(|e| e.to_string())?;
            if let Some(options) = &p.compression {
                let v = serde_json::to_value(options).map_err(|e| e.to_string())?;
                smartzip_archive::write::WriteOptions::from_preset(v).map_err(|e| e.to_string())?;
            }
        }
        if preset.is_some()
            && !(replace && cfg.resolved.values.presets.contains_key(&name))
            && cfg.resolved.values.available_presets().contains_key(&name)
        {
            return Err("这个预设名已使用，请换一个名称。".into());
        }
        if preset.is_none() && !cfg.resolved.values.presets.contains_key(&name) {
            return Err("不能移除内置预设".into());
        }
        let path = cfg.edit_path.clone();
        let value = preset
            .map(toml::Value::try_from)
            .transpose()
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string());
        self.background(move || {
            let changes = std::collections::BTreeMap::from([(format!("presets.{name}"), value)]);
            LibraryMessage::ConfigSaved(
                smartzip_config::portable::apply(&path, &changes)
                    .map_err(|e| e.to_string())
                    .and_then(|_| library::load_config(&LibraryOptions::default()))
                    .map(Box::new),
            )
        });
        cx.notify();
        Ok(())
    }
    /// Route a shell handoff through the same effective profile as a direct
    /// desktop action. A missing or mismatched preset never starts a default job.
    fn open_request(
        &mut self,
        request: crate::new_open_request::OpenRequest,
    ) -> Result<bool, String> {
        use crate::new_open_request::OpenIntent;
        use smartzip_config::PresetAction;
        let intent = match request.intent {
            OpenIntent::Default if self.preferences.extract_on_open => OpenIntent::QuickExtract,
            OpenIntent::Default => OpenIntent::Preview,
            i => i,
        };
        if request.paths.is_empty() && intent != OpenIntent::Create {
            return Ok(false);
        }
        if intent == OpenIntent::Preview {
            self.enqueue(request.paths, TaskOperation::List);
            return Ok(false);
        }
        let mut resolved = self.config.as_ref().ok_or("配置尚未就绪")?.resolved.clone();
        let create = intent == OpenIntent::Create;
        let action = if create {
            PresetAction::Create
        } else {
            PresetAction::Extract
        };
        let preset = request
            .preset
            .as_deref()
            .map(|name| resolved.apply_preset(name, action))
            .transpose()
            .map_err(|e| format!("预设不可用：{e}"))?;
        let mut settings = if create || preset.is_some() {
            TaskSettings::default()
        } else {
            self.settings.clone()
        };
        if create {
            let Some(preset) = preset else {
                self.composer_paths.extend(request.paths);
                self.requested_page = Some(Page::Create);
                return Ok(false);
            };
            let options = crate::runtime::operations::Creation::from_preset(preset)?;
            let open_dialog = options.encrypted || request.paths.is_empty();
            settings.creation = Some(options);
            if open_dialog {
                self.configure(JobRequest {
                    operation: TaskOperation::Create,
                    paths: request.paths,
                    settings,
                    resolved: Some(resolved),
                });
                return Ok(false);
            }
        }
        self.submit(JobRequest {
            operation: if create {
                TaskOperation::Create
            } else {
                TaskOperation::Extract
            },
            paths: request.paths,
            settings,
            resolved: Some(resolved),
        });
        Ok(true)
    }
    pub(super) fn configure(&mut self, request: JobRequest) {
        self.requested_page = Some(if request.operation == TaskOperation::Create {
            Page::Create
        } else {
            Page::Tools
        });
        self.composer_request = Some(request);
        self.requested_mode = Some(false);
    }
    pub(super) fn submit(&mut self, request: JobRequest) {
        if self.quitting || request.paths.is_empty() {
            return;
        }
        self.message.clear();
        match request.operation {
            TaskOperation::List => {
                self.previews.enqueue(request);
                self.preview_revision += 1;
            }
            TaskOperation::Detect => {
                for p in &request.paths {
                    self.queue.enqueue(JobRequest {
                        paths: vec![p.clone()],
                        ..request.clone()
                    });
                }
                self.requested_page = Some(Page::Tasks);
            }
            _ => {
                self.queue.enqueue(request);
                self.requested_page = Some(Page::Tasks);
            }
        }
    }
    pub(super) fn enqueue(&mut self, paths: Vec<PathBuf>, operation: TaskOperation) {
        self.enqueue_with_hold(paths, operation, false);
    }

    pub(super) fn enqueue_with_hold(
        &mut self,
        paths: Vec<PathBuf>,
        operation: TaskOperation,
        hold: bool,
    ) {
        if self.quitting {
            return;
        }
        if paths.is_empty() {
            return;
        }
        let Some(config) = &self.config else {
            self.message = "配置尚未就绪，请在设置中重新加载并解决错误".into();
            return;
        };
        let settings = self.settings.clone();
        let resolved = Some(config.resolved.clone());
        if operation == TaskOperation::List {
            for path in paths {
                self.previews.enqueue(JobRequest {
                    operation,
                    paths: vec![path],
                    settings: settings.clone(),
                    resolved: resolved.clone(),
                });
            }
            self.preview_revision += 1;
        } else if operation == TaskOperation::Detect {
            for path in paths {
                self.queue.enqueue(JobRequest {
                    operation,
                    paths: vec![path],
                    settings: settings.clone(),
                    resolved: resolved.clone(),
                });
            }
        } else {
            let request = JobRequest {
                operation,
                paths,
                settings,
                resolved,
            };
            if hold {
                self.queue.enqueue_held(request);
            } else {
                self.queue.enqueue(request);
            }
        }
        self.message.clear();
    }
    pub(super) fn edit_settings(
        &mut self,
        target: Option<u64>,
        edit: impl FnOnce(&mut TaskSettings),
    ) {
        if let Some(id) = target {
            if let Err(error) = self.queue.update_settings(id, edit) {
                self.message = error.into();
            }
        } else {
            edit(&mut self.settings);
            self.queue.apply_global_settings(&self.settings);
        }
    }
    pub(super) fn background(&mut self, f: impl FnOnce() -> LibraryMessage + Send + 'static) {
        if self.library_busy {
            self.message = "请等待当前数据操作完成".into();
            return;
        }
        self.library_busy = true;
        let tx = self.sender.clone();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
    }
}
